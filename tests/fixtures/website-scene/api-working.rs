//! Order totals, and the webhooks that announce each placed order.

use std::time::Duration;

use serde::Serialize;
use tokio::time::sleep;

use crate::webhooks::{Delivery, DeliveryError, Endpoint};

/// The flat shipping charge, in cents, added to every order.
pub const SHIPPING_CENTS: u64 = 17;

#[derive(Debug, Clone, Serialize)]
pub struct LineItem {
    pub sku: String,
    pub quantity: u32,
    pub unit_cents: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderSummary {
    pub items: usize,
    pub subtotal_cents: u64,
    pub total_cents: u64,
}

/// The order's total in cents, shipping included. An empty cart costs nothing.
pub fn orders(cart: &[u64]) -> u64 {
    if cart.is_empty() {
        return 0;
    }
    cart.iter().sum::<u64>() + SHIPPING_CENTS
}

pub fn summarize(items: &[LineItem]) -> OrderSummary {
    let lines: Vec<u64> = items
        .iter()
        .map(|item| item.unit_cents * u64::from(item.quantity))
        .collect();
    OrderSummary {
        items: items.len(),
        subtotal_cents: lines.iter().sum(),
        total_cents: orders(&lines),
    }
}

/// How a failed webhook delivery is retried.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    /// The wait before retry `attempt`, doubling from the base delay.
    pub fn delay(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(1 << attempt.min(16))
            .min(self.max_delay)
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

/// Announces a placed order to every subscribed endpoint, and returns the
/// deliveries that still failed after their retries.
pub async fn announce(
    endpoints: &[Endpoint],
    summary: &OrderSummary,
    policy: &RetryPolicy,
) -> Vec<DeliveryError> {
    let mut failures = Vec::new();
    for endpoint in endpoints {
        let delivery = Delivery::new(endpoint, summary);
        let mut attempt = 0;
        loop {
            match delivery.send().await {
                Ok(()) => break,
                Err(error) if error.is_retryable() && attempt + 1 < policy.attempts => {
                    sleep(policy.delay(attempt)).await;
                    attempt += 1;
                }
                Err(error) => {
                    failures.push(error);
                    break;
                }
            }
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_include_shipping() {
        assert_eq!(orders(&[250, 1_000]), 1_267);
    }

    #[test]
    fn empty_cart_totals_zero() {
        assert_eq!(orders(&[]), 0);
    }

    #[test]
    fn retries_back_off_up_to_the_cap() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay(0), Duration::from_millis(500));
        assert_eq!(policy.delay(3), Duration::from_secs(4));
        assert_eq!(policy.delay(10), Duration::from_secs(30));
    }
}
