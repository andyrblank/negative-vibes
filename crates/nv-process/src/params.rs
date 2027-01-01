use nv_film::FilmProfile;
use serde::{Deserialize, Serialize};

pub use crate::curves::{Curve, Curves};
pub use crate::deconv::DeconvParams;
pub use crate::detail::DetailParams;
pub use crate::dust::DustParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageType {
    ColourNegative,
    BwNegative,
    Positive,
    /// Kodachrome slides: the positive path, but its dyes are not transparent
    /// to infrared, so the infrared channel cannot find its dust (F§3).
    Kodachrome,
}

impl ImageType {
    /// Only colour negatives can use the infrared pass and its dust mask.
    pub fn supports_infrared(self) -> bool {
        self == ImageType::ColourNegative
    }

    /// Slides, which are not inverted.
    pub fn is_positive(self) -> bool {
        matches!(self, ImageType::Positive | ImageType::Kodachrome)
    }
}

/// How the film's density becomes a picture (DESIGN.md §7.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rendering {
    /// "By Picture": density stretched to fill the range, with the colour axis guessed from
    /// the picture. What every roll made before there was a choice uses.
    #[default]
    Classic,
    /// "By Film", colour negatives only: the film's own neutral line, then the contrast
    /// of photographic paper.
    Print,
}

/// What the photo print measures on a picture.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PrintFit {
    /// The density that prints as mid-grey.
    pub mid: f32,
    /// How far the picture's median red and blue lie off the film's neutral line.
    pub cast: [f32; 2],
    /// Skin that would come out pink: how much less blue it needs, and how sure it is that this is
    /// skin (0 to 1). Absent without skin, or if measured on a roll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skin: Option<[f32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversionParams {
    #[serde(default)]
    pub rendering: Rendering,
    /// The print's brightness and balance, fixed by roll analysis. `None`
    /// measures them on the picture.
    #[serde(default)]
    pub print: Option<PrintFit>,
    /// Override film base [R,G,B] in [0,1]. `None` → auto-estimate from borders.
    pub film_base: Option<[f32; 3]>,
    /// Exposure offset in stops (applied as `2^stops` multiplier on density scale).
    pub exposure: f32,
    /// High-percentile clip fraction for D_max (default 0.0016 = 0.16%).
    pub tolerance: f32,
    /// Apply dye-gamma alignment (CCR) from film profile.
    pub auto_ccr: bool,
    /// Colour cast removal in [0, 1]. The photo print takes out this share of
    /// the picture's own cast. Classic: how far red and blue are lined up with
    /// green along the picture's own neutral axis (DESIGN.md §7.4 step 5).
    pub cast_removal: f32,
    /// Per-channel `D_max` fixed by roll analysis. `None` measures it on the
    /// picture, which makes every frame of a roll find its own range.
    pub d_max: Option<[f32; 3]>,
    /// `(offset, slope)` of red and blue against green, fixed by roll
    /// analysis. `None` fits it on the picture.
    pub cast_fit: Option<[[f32; 2]; 3]>,
    /// The part of the image that is picture, as fractions `[x0, y0, x1, y1]`
    /// (the frame's crop on a preview that holds several frames). Automatic
    /// measurements look inside it. `None` means the whole image, less its
    /// border.
    pub region: Option<[f32; 4]>,
    /// `(min, max)` per channel that a positive is normalised to, fixed from
    /// the whole picture so tiles of it agree. `None` measures the pixels it is given.
    #[serde(default)]
    pub positive_range: Option<[[f32; 2]; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToneParams {
    /// Output black point in [0,1]. Pixels at or below map to 0.
    pub black_point: f32,
    /// Output white point in [0,1]. Pixels at or above map to 1.
    pub white_point: f32,
    /// Midtone gamma (>1 = brighter midtones). Applied as x^(1/midtone).
    pub midtone: f32,
    /// Contrast boost in [-1, 1]. 0 = none; positive = more contrast.
    pub contrast: f32,
    /// Per-channel gain applied to the converted image before the points
    /// (white balance). The grey pipette sets it.
    pub balance: [f32; 3],
    /// Master and per-channel curves, applied last, in the perceptual encoding.
    pub curves: Curves,
}

impl Default for ToneParams {
    fn default() -> Self {
        Self { black_point: 0.0, white_point: 1.0, midtone: 1.0, contrast: 0.0, balance: [1.0; 3], curves: Curves::default() }
    }
}

/// All adjustable processing parameters for one frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessParams {
    pub image_type: ImageType,
    pub profile: FilmProfile,
    pub conversion: ConversionParams,
    pub tone: ToneParams,
    /// Dust removal (stage 2).
    #[serde(default)]
    pub dust: DustParams,
    /// Deconvolution against the scanner's measured spread function (stage 3b),
    /// before conversion because that is where the blur happened.
    #[serde(default)]
    pub deconv: crate::deconv::DeconvParams,
    /// Sharpening and noise reduction (stage 7).
    #[serde(default)]
    pub detail: DetailParams,
    /// Saturation, colour wheel, faded-colour restoration, colour-to-grey (stage 6).
    #[serde(default)]
    pub colour: crate::colour::ColourParams,
    /// The scanner's IT8 profile, for slides (F§11).
    #[serde(default)]
    pub input: Option<crate::input::InputProfile>,
}

impl ProcessParams {
    /// Converted as a photo print: only colour negatives are.
    pub(crate) fn is_print(&self) -> bool {
        self.conversion.rendering == Rendering::Print && self.image_type == ImageType::ColourNegative
    }

    pub(crate) fn uses_infrared(&self) -> bool {
        self.image_type.supports_infrared() && self.dust.method == crate::DustMethod::Infrared
    }

    /// The render and its tile margins must agree, including for manual repairs.
    pub(crate) fn dust_active(&self, has_ir: bool) -> bool {
        self.dust.mode != crate::DustMode::Off && (self.dust.method == crate::DustMethod::Software || (has_ir && self.uses_infrared()) || !self.dust.include.is_empty())
    }
}
