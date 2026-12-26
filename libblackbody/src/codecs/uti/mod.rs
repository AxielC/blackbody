//! Reader for the JPEGs of the UNI-T UTi160S thermal camera.
//!
//! The file is a plain 240x320 JPEG (what any viewer shows) followed by proprietary blocks.
//! All blocks are located counting back from a fixed 72-byte footer, because the length of the
//! leading JPEG varies. Layout, little-endian, with `T` the start of the temperature block:
//!
//! | Range                | Content                                                     |
//! |----------------------|-------------------------------------------------------------|
//! | `0 .. T-546`         | JPEG as rendered by the camera, ending in `FF D9`            |
//! | `T-544 .. T-32`      | 256-colour palette, RGB565                                  |
//! | `T-28 .. T-24`       | `f32` emissivity (probable, 0.95 in the only sample)         |
//! | `T-24 .. T-12`       | `f32` max, min and centre temperature in °C                  |
//! | `T-12 .. T`          | 3x (`u16`, `u16`) positions of min, max, centre, in the     |
//! |                      | 240x320 JPEG scale (halve for thermal pixels)               |
//! | `T .. T+76800`       | 160 rows x 120 columns of `f32` °C                          |
//! | next 76800           | 8-bit grayscale render, 240x320 (unused here)               |
//! | next 921600          | visible photo, 480x640, 3 bytes per pixel (RGB assumed)     |
//! | last 72              | footer with `240*320` at +32 and the model name at +44       |
//!
//! Only one sample file has been analysed, so everything marked "probable" or "assumed" is
//! unconfirmed.

use std::path::PathBuf;

use imgref::{Img, ImgVec};
use rgb::RGB8;
use uom::si::f32::ThermodynamicTemperature;
use uom::si::thermodynamic_temperature::degree_celsius;

use crate::camera::CameraMetadata;
use crate::capture::CaptureParameters;
use crate::thermal::{ThermVec, into_temp, into_therm_vec};
use crate::{Measurement, ThermogramTrait};

const FOOTER_LEN: usize = 72;
const THERMAL_WIDTH: usize = 120;
const THERMAL_HEIGHT: usize = 160;
const THERMAL_BYTES: usize = THERMAL_WIDTH * THERMAL_HEIGHT * 4;
const GRAY_BYTES: usize = 240 * 320;
const VISUAL_WIDTH: usize = 480;
const VISUAL_HEIGHT: usize = 640;
const VISUAL_BYTES: usize = VISUAL_WIDTH * VISUAL_HEIGHT * 3;
const PALETTE_BYTES: usize = 512;
/// Bytes between the end of the JPEG and the start of the temperatures:
/// 2 zero bytes, the palette, 4 zero bytes and the 28-byte header.
const GAP_BEFORE_TEMPS: usize = 2 + PALETTE_BYTES + 4 + 28;

/// The decoded contents of a UTi160S JPEG.
#[derive(Clone, Debug)]
pub struct UtiThermogram {
    pub file_path: Option<PathBuf>,
    /// Model name from the footer, e.g. `UTi160S`.
    pub model: String,
    /// Emissivity as recorded in the header (probable, not yet confirmed).
    pub emissivity: f32,
    /// Maximum, minimum and centre temperature from the header, in °C.
    pub header_max: f32,
    pub header_min: f32,
    pub header_center: f32,
    /// Positions of min, max and centre in thermal pixels.
    pub min_xy: (u32, u32),
    pub max_xy: (u32, u32),
    pub center_xy: (u32, u32),
    /// The camera's own colour palette, 256 entries.
    pub palette: Vec<[f32; 3]>,
    pub thermal_buffer: ThermVec,
    /// Visible photo as RGB bytes, 480x640.
    pub visual_rgb: Vec<u8>,
}

impl UtiThermogram {
    pub fn from_file(file_path: &std::path::Path) -> Option<UtiThermogram> {
        let bytes = std::fs::read(file_path).ok()?;
        let mut thermogram = decode_uti(&bytes)?;
        thermogram.file_path = Some(file_path.to_path_buf());
        Some(thermogram)
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<UtiThermogram> {
        decode_uti(bytes)
    }

    /// Cheap check on the footer and the JPEG framing; no temperature data is decoded.
    pub fn matches_magic(bytes: &[u8]) -> bool {
        locate(bytes).is_some()
    }
}

/// Returns the start of the temperature block and the model name if the layout fits.
fn locate(bytes: &[u8]) -> Option<(usize, String)> {
    let footer_start = bytes.len().checked_sub(FOOTER_LEN)?;
    let footer = &bytes[footer_start..];
    if &footer[32..39] != b"240*320" || &footer[44..47] != b"UTi" {
        return None;
    }
    let model_bytes = &footer[44..56];
    let end = model_bytes.iter().position(|&b| b == 0).unwrap_or(model_bytes.len());
    let model = std::str::from_utf8(&model_bytes[..end]).ok()?.to_string();

    let temps_start = footer_start.checked_sub(THERMAL_BYTES + GRAY_BYTES + VISUAL_BYTES)?;
    let jpeg_end = temps_start.checked_sub(GAP_BEFORE_TEMPS)?;
    if jpeg_end < 4 || bytes[..2] != [0xFF, 0xD8] || bytes[jpeg_end - 2..jpeg_end] != [0xFF, 0xD9] {
        return None;
    }
    Some((temps_start, model))
}

fn f32_at(bytes: &[u8], pos: usize) -> f32 {
    f32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap())
}

fn u16_at(bytes: &[u8], pos: usize) -> u32 {
    u32::from(u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap()))
}

/// Decode a UTi160S JPEG, returning `None` if the layout does not match or values are absurd.
pub fn decode_uti(bytes: &[u8]) -> Option<UtiThermogram> {
    let (temps_start, model) = locate(bytes)?;

    let header = temps_start - 28;
    let emissivity = f32_at(bytes, header);
    let header_max = f32_at(bytes, header + 4);
    let header_min = f32_at(bytes, header + 8);
    let header_center = f32_at(bytes, header + 12);
    // Positions are in the 240x320 JPEG scale; the thermal matrix is half that.
    let xy = |pos: usize| (u16_at(bytes, pos) / 2, u16_at(bytes, pos + 2) / 2);
    let min_xy = xy(header + 16);
    let max_xy = xy(header + 20);
    let center_xy = xy(header + 24);

    let temps = &bytes[temps_start..temps_start + THERMAL_BYTES];
    let values: Vec<f32> =
        temps.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    // A corrupt or different layout would show up as non-physical temperatures.
    if values.iter().any(|v| !v.is_finite() || !(-100.0..=2000.0).contains(v)) {
        return None;
    }

    let palette_start = temps_start - GAP_BEFORE_TEMPS + 2;
    let palette: Vec<[f32; 3]> = bytes[palette_start..palette_start + PALETTE_BYTES]
        .chunks_exact(2)
        .map(|c| {
            let v = u16::from_le_bytes([c[0], c[1]]);
            let expand = |x: u16, bits: u32| f32::from(x) / ((1u32 << bits) - 1) as f32;
            [expand(v >> 11, 5), expand((v >> 5) & 0x3F, 6), expand(v & 0x1F, 5)]
        })
        .collect();

    let visual_start = temps_start + THERMAL_BYTES + GRAY_BYTES;
    let visual_rgb = bytes[visual_start..visual_start + VISUAL_BYTES].to_vec();

    Some(UtiThermogram {
        file_path: None,
        model,
        emissivity,
        header_max,
        header_min,
        header_center,
        min_xy,
        max_xy,
        center_xy,
        palette,
        thermal_buffer: into_therm_vec::<degree_celsius>(values, THERMAL_WIDTH, THERMAL_HEIGHT),
        visual_rgb,
    })
}

impl ThermogramTrait for UtiThermogram {
    fn thermal(&self) -> &ThermVec {
        &self.thermal_buffer
    }

    fn visual(&self) -> Option<ImgVec<RGB8>> {
        let pixels = self.visual_rgb.chunks_exact(3).map(|c| RGB8::new(c[0], c[1], c[2])).collect();
        Some(Img::new(pixels, VISUAL_WIDTH, VISUAL_HEIGHT))
    }

    fn path(&self) -> Option<&PathBuf> {
        self.file_path.as_ref()
    }

    fn palette(&self) -> Option<Vec<[f32; 3]>> {
        Some(self.palette.clone())
    }

    fn camera_metadata(&self) -> CameraMetadata {
        CameraMetadata {
            make: Some("UNI-T".to_string()),
            model: Some(self.model.clone()),
            ..Default::default()
        }
    }

    fn capture_parameters(&self) -> CaptureParameters {
        let plausible = self.emissivity > 0.0 && self.emissivity <= 1.0;
        CaptureParameters {
            emissivity: plausible.then_some(self.emissivity),
            ..Default::default()
        }
    }

    fn embedded_render_range(&self) -> Option<[ThermodynamicTemperature; 2]> {
        Some([
            into_temp::<degree_celsius>(self.header_min),
            into_temp::<degree_celsius>(self.header_max),
        ])
    }

    /// The three spots the camera shows on screen: centre, hottest and coldest.
    fn measurements(&self) -> Vec<Measurement> {
        let spot = |label: &str, (x, y): (u32, u32)| Measurement::Spot {
            label: label.to_string(),
            x,
            y,
        };
        vec![
            spot("Center", self.center_xy),
            spot("Max", self.max_xy),
            spot("Min", self.min_xy),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use uom::si::thermodynamic_temperature::degree_celsius;

    use super::*;
    use crate::Thermogram;

    fn sample() -> Vec<u8> {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/thermograms/");
        std::fs::read(Path::new(dir).join("unit_uti160s_1.jpg")).expect("UTi160S test thermogram")
    }

    #[test]
    fn decodes_the_sample() {
        let t = UtiThermogram::from_bytes(&sample()).expect("decodes");
        assert_eq!(t.model, "UTi160S");
        assert_eq!(t.thermal_shape(), [160, 120]);
        assert_eq!(t.palette.len(), 256);
        let visual = t.visual().expect("visual");
        assert_eq!((visual.width(), visual.height()), (480, 640));
    }

    /// The header values and the temperature matrix must agree; that is what proves the offsets.
    #[test]
    fn header_matches_the_matrix() {
        let t = UtiThermogram::from_bytes(&sample()).unwrap();
        let c = |v: ThermodynamicTemperature| v.get::<degree_celsius>();
        assert!((c(t.max_temp()) - t.header_max).abs() < 1e-3);
        assert!((c(t.min_temp()) - t.header_min).abs() < 1e-3);
        let at = |(x, y): (u32, u32)| c(t.thermal()[(x as usize, y as usize)]);
        assert!((at(t.max_xy) - t.header_max).abs() < 1e-3);
        assert!((at(t.min_xy) - t.header_min).abs() < 1e-3);
        assert!((at(t.center_xy) - t.header_center).abs() < 1e-3);
        assert_eq!(t.measurements().len(), 3);
        assert_eq!(t.capture_parameters().emissivity, Some(0.95));
    }

    #[test]
    fn routes_through_thermogram_and_leaves_other_jpegs_alone() {
        assert!(matches!(Thermogram::from_bytes(&sample()), Ok(Thermogram::Uti(_))));
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/thermograms/");
        let flir = std::fs::read(Path::new(dir).join("flir_e5_2-pip.jpg")).unwrap();
        assert!(!UtiThermogram::matches_magic(&flir));
        assert!(matches!(Thermogram::from_bytes(&flir), Ok(Thermogram::Flir(_))));
    }

    #[test]
    fn truncated_or_altered_files_are_rejected() {
        let bytes = sample();
        assert!(UtiThermogram::from_bytes(&bytes[..bytes.len() - 100]).is_none());
        let mut broken = bytes.clone();
        let n = broken.len();
        broken[n - 72 + 44] = b'X';
        assert!(UtiThermogram::from_bytes(&broken).is_none());
    }
}
