The empty cart is the edge case. `orders` currently adds the fixed **17** even when the cart has no items.

I would return zero before summing and add an empty-cart test next to the ordinary totals. The existing calculation can stay as it is for non-empty carts.
