//! Film measured with an Epson Perfection V500 Photo.

use crate::profile::{FilmProfile, MeasuredOn};

/// Where grey lies on a colour negative whose stock is not known: red and blue
/// density as `(offset, slope)` against green.
///
/// The mean of the two stocks measured so far, Kodak GC 400 and Kodak 200 of
/// 2004 (below), scanned on an Epson V500 and fitted to the photo
/// lab's own prints. Red is nearly the same on both; blue differs by 0.07 in
/// offset and 0.07 in slope, which is what picking the stock is worth.
pub const GENERIC_NEUTRAL: [[f32; 2]; 2] = [[0.044, 0.685], [0.017, 0.775]];

/// How much of the other two densities a colour negative's red, green and blue hold, undone: the
/// rows make red, green and blue, and each sums to one, so grey stays grey. Red is the one that
/// matters. Uncorrected, skin has two thirds of its colour.
///
/// Fitted to the same prints as the neutral lines. A fit to either stock alone brought the other
/// closer to its prints as well, so this is the scanner's and not one film's.
pub const GENERIC_MIX: [[f32; 3]; 3] = [[1.35, -0.45, 0.10], [0.0, 0.92, 0.08], [-0.15, 0.20, 0.95]];

/// The scanner, as the window and the rolls name it.
pub const SCANNER: &str = "Epson Perfection V500 Photo";

/// Whether `scanner`, its maker and model or its SANE device name, is this one.
pub fn is_v500(scanner: &str) -> bool {
    scanner.starts_with("epson_v500:") || scanner.to_ascii_lowercase().contains("perfection v500")
}

/// A stock whose neutral line was fitted to a photo lab's prints of the same negatives
/// (DESIGN.md §7.4). Everything else is the generic negative's: a print says where grey lies, and
/// nothing reliable about crosstalk. Rolls refer to the `id`, so it stays when a name changes.
fn fitted_to_prints(id: &str, name: &str, iso: u32, base_rgb: [f32; 3], neutral: [[f32; 2]; 2], frames: u32) -> FilmProfile {
    FilmProfile {
        id: id.into(),
        vendor: "Kodak".into(),
        name: name.into(),
        iso,
        base_rgb,
        neutral: Some(neutral),
        measured_on: Some(MeasuredOn {
            device: SCANNER.into(),
            date: "2027-01-01".into(),
            method: format!("neutral line fitted to a photo lab's prints of {frames} frames from 2004"),
        }),
        ..FilmProfile::generic_colour_negative()
    }
}

/// The colour negatives measured on this scanner. In the film's edge print: "Kodak 200-7" and
/// "GC 400".
pub(crate) fn profiles() -> [FilmProfile; 2] {
    [
        fitted_to_prints("kodak-200", "Gold 200", 200, [0.43, 0.44, 0.35], [[0.021, 0.68], [0.052, 0.738]], 8),
        fitted_to_prints("kodak-gc-400", "GC 400 (UltraMax 400)", 400, [0.38, 0.33, 0.29], [[0.062, 0.69], [-0.02, 0.81]], 7),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin_profiles;

    #[test]
    fn the_mix_keeps_grey_and_a_measured_film_keeps_its_own() {
        assert!(GENERIC_MIX.iter().all(|r| (r.iter().sum::<f32>() - 1.0).abs() < 1e-5));
        assert!(profiles().iter().all(|p| p.mix() == GENERIC_MIX));
        let mut own = profiles()[0].clone();
        own.crosstalk = [[1.0, -0.2, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert!((own.mix()[0][0] - 1.25).abs() < 1e-5 && (own.mix()[0][1] + 0.25).abs() < 1e-5);
    }

    /// The generic line stands for the measured stocks: their mean, or it is nobody's.
    #[test]
    fn the_generic_neutral_line_is_the_mean_of_the_measured_stocks() {
        let lines: Vec<_> = builtin_profiles().into_iter().filter_map(|p| p.neutral).collect();
        assert_eq!(lines.len(), 2);
        for c in 0..2 {
            for i in 0..2 {
                let mean = lines.iter().map(|l| l[c][i]).sum::<f32>() / 2.0;
                assert!((GENERIC_NEUTRAL[c][i] - mean).abs() < 0.003, "{c} {i}: {mean}");
            }
        }
    }
}
