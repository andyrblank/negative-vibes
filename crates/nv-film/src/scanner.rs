//! Which film profiles to offer for a scanner.
//!
//! A scanner sees a film's dyes through its own light and filters, so a measured profile belongs
//! to the film *and* the scanner it was measured on.

use crate::{all_profiles, builtin_profiles, profile::FilmProfile};

/// The profiles to choose from for film scanned on `scanner` (its maker and model).
pub fn profiles_for(scanner: &str) -> Vec<FilmProfile> {
    offer(all_profiles(), scanner)
}

/// Of the shipped profiles: the generic ones, those measured on this scanner, and the estimated
/// ones of a kind of film for which it has no measured ones. The user's own are always there.
fn offer(all: Vec<FilmProfile>, scanner: &str) -> Vec<FilmProfile> {
    let shipped = builtin_profiles();
    let measured_here = |p: &FilmProfile| p.measured_on.as_ref().is_some_and(|m| m.device.eq_ignore_ascii_case(scanner));
    let has_measured = |p: &FilmProfile| shipped.iter().any(|s| s.kind == p.kind && measured_here(s));
    all.into_iter()
        .filter(|p| {
            let own = !shipped.iter().any(|s| s.id == p.id);
            own || p.vendor == "Generic" || measured_here(p) || (p.measured_on.is_none() && !has_measured(p))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(scanner: &str) -> Vec<String> {
        let own = FilmProfile { id: "me-film".into(), vendor: "Me".into(), name: "Film".into(), ..FilmProfile::identity() };
        let all = builtin_profiles().into_iter().chain([own]).collect();
        offer(all, scanner).into_iter().filter(|p| p.vendor != "Generic").map(|p| format!("{} {}", p.vendor, p.name)).collect()
    }

    #[test]
    fn each_scanner_offers_the_films_measured_on_it() {
        assert_eq!(names(crate::epson_v500::SCANNER), ["Kodak T-MAX 400", "Kodak Gold 200", "Kodak GC 400 (UltraMax 400)", "Me Film"]);
        for other in ["Plustek OpticFilm 8200i", ""] {
            assert_eq!(names(other), ["Kodak Portra 400", "Kodak Gold 200", "Fujifilm Superia 400", "Kodak T-MAX 400", "Me Film"]);
        }
        let gold = |scanner| offer(builtin_profiles(), scanner).into_iter().find(|p| p.name == "Gold 200").unwrap();
        assert!(gold(crate::epson_v500::SCANNER).measured_on.is_some() && gold("").measured_on.is_none());
    }
}
