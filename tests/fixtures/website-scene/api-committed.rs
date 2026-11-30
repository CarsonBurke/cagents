//! Order totals, and the webhooks that announce each placed order.

use std::time::Duration;

use serde::Serialize;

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

/// The order's total in cents, shipping included.
pub fn orders(cart: &[u64]) -> u64 {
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
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_delay: Duration::from_millis(500),
        }
    }
}

/// Announces a placed order to every subscribed endpoint, and returns the
/// deliveries that failed.
pub async fn announce(
    endpoints: &[Endpoint],
    summary: &OrderSummary,
    policy: &RetryPolicy,
) -> Vec<DeliveryError> {
    let mut failures = Vec::new();
    for endpoint in endpoints {
        let delivery = Delivery::new(endpoint, summary);
        if let Err(error) = delivery.send().await {
            failures.push(error);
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
}
