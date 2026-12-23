//! The sizes a page can be zoomed to. Chromium keeps a zoom level for each
//! site, each level a fifth larger than the one before; the person steps
//! through the percentages other browsers offer.

/// The percentages zooming steps through, as Chrome does.
const PERCENTS: [u32; 17] = [
    25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500,
];

/// A page's own size.
pub const FULL: u32 = 100;

/// How much larger each of Chromium's zoom levels is than the one before.
const LEVEL: f64 = 1.2;

/// The percentage of Chromium's zoom `level`, as it is shown.
pub fn percent(level: f64) -> u32 {
    (LEVEL.powf(level) * 100.0).round().clamp(1.0, 1000.0) as u32
}

/// Chromium's level for `percent`.
pub fn level(percent: u32) -> f64 {
    (f64::from(percent.max(1)) / 100.0).log(LEVEL)
}

/// The percentage one step larger or smaller than `percent`, or its own size
/// for a `step` of none. The largest and smallest stay as they are.
pub fn step(percent: u32, step: i8) -> u32 {
    match step {
        0 => FULL,
        1.. => PERCENTS
            .into_iter()
            .find(|&larger| larger > percent)
            .unwrap_or(percent),
        ..0 => PERCENTS
            .into_iter()
            .rev()
            .find(|&smaller| smaller < percent)
            .unwrap_or(percent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_percentage_survives_chromiums_levels() {
        assert_eq!(level(FULL), 0.0);
        for shown in PERCENTS {
            assert_eq!(percent(level(shown)), shown);
        }
    }

    #[test]
    fn zooming_steps_through_the_percentages_and_stops_at_the_ends() {
        assert_eq!(step(100, 1), 110);
        assert_eq!(step(110, -1), 100);
        assert_eq!(step(175, 0), 100);
        // Between two, as another build's steps could leave a site.
        assert_eq!(step(120, 1), 125);
        assert_eq!(step(120, -1), 110);
        assert_eq!(step(500, 1), 500);
        assert_eq!(step(25, -1), 25);
    }
}
