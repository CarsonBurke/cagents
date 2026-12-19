//! The regularized incomplete gamma function, for evaluating a demand's
//! moment-matched Gamma distribution. Series and continued-fraction
//! evaluations follow the usual split at `x = a + 1`, where each converges
//! quickly; both stop at a relative tolerance well below what routing needs.

const ITERATIONS: usize = 200;
const EPSILON: f64 = 1e-12;
const TINY: f64 = 1e-300;

/// `ln Γ(x)` for `x > 0`, by the Lanczos approximation (g = 7, n = 9), which
/// is accurate to about fifteen significant digits.
pub(super) fn ln_gamma(x: f64) -> f64 {
    const COEFFICIENTS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        // Reflection keeps the approximation in its accurate range.
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let t = x + 7.5;
    let sum = COEFFICIENTS[1..]
        .iter()
        .enumerate()
        .fold(COEFFICIENTS[0], |sum, (index, coefficient)| {
            sum + coefficient / (x + index as f64 + 1.0)
        });
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + sum.ln()
}

/// The regularized lower incomplete gamma function `P(a, x)`: the
/// probability that a Gamma(`a`, 1) variable is at most `x`.
pub(super) fn lower_regularized(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if !x.is_finite() {
        return 1.0;
    }
    if x < a + 1.0 {
        series(a, x)
    } else {
        1.0 - continued_fraction(a, x)
    }
    .clamp(0.0, 1.0)
}

fn prefactor(a: f64, x: f64) -> f64 {
    (a * x.ln() - x - ln_gamma(a)).exp()
}

fn series(a: f64, x: f64) -> f64 {
    let mut term = 1.0 / a;
    let mut sum = term;
    let mut denominator = a;
    for _ in 0..ITERATIONS {
        denominator += 1.0;
        term *= x / denominator;
        sum += term;
        if term.abs() < sum.abs() * EPSILON {
            break;
        }
    }
    sum * prefactor(a, x)
}

/// The upper function `Q(a, x)` by Lentz's method.
fn continued_fraction(a: f64, x: f64) -> f64 {
    let mut b = x + 1.0 - a;
    let mut c = 1.0 / TINY;
    let mut d = 1.0 / b;
    let mut h = d;
    for index in 1..=ITERATIONS {
        let an = -(index as f64) * (index as f64 - a);
        b += 2.0;
        d = an * d + b;
        if d.abs() < TINY {
            d = TINY;
        }
        c = b + an / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if (delta - 1.0).abs() < EPSILON {
            break;
        }
    }
    prefactor(a, x) * h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_values() {
        // Γ(5) = 24, Γ(1/2) = √π.
        assert!((ln_gamma(5.0) - 24f64.ln()).abs() < 1e-12);
        assert!((ln_gamma(0.5) - std::f64::consts::PI.sqrt().ln()).abs() < 1e-12);
        // P(1, x) is the exponential CDF.
        for x in [0.01, 0.5, 1.0, 3.0, 20.0] {
            assert!((lower_regularized(1.0, x) - (1.0 - (-x).exp())).abs() < 1e-10);
        }
        // P(a, a) tends to one half from above as a grows; for a = 2 the
        // closed form is 1 - 3/e².
        let closed = 1.0 - 3.0 * (-2f64).exp();
        assert!((lower_regularized(2.0, 2.0) - closed).abs() < 1e-10);
        // A very concentrated distribution is a step at its mean.
        assert!(lower_regularized(10_000.0, 9_000.0) < 1e-10);
        assert!(lower_regularized(10_000.0, 11_000.0) > 1.0 - 1e-10);
        // A very dispersed one keeps most of its mass near zero.
        assert!(lower_regularized(0.01, 1e-6) > 0.8);
    }
}
