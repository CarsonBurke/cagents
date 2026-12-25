use iced_core::Size;
use iced_graphics::Viewport;

/// A window across three 4K monitors is wider than some GPUs draw: it is
/// drawn smaller, showing the same.
#[test]
fn a_view_larger_than_the_gpu_draws_is_scaled_down_whole() {
    let viewport = Viewport::with_physical_size(Size::new(11520, 2160), 1.5);
    let within = viewport.within(8192).expect("too wide as it is");
    assert_eq!(within.physical_size(), Size::new(8192, 1536));
    assert_eq!(
        within.physical_size(),
        Viewport::size_within(viewport.physical_size(), 8192),
        "the surface is configured to the size that is drawn"
    );
    let (drawn, whole) = (within.logical_size(), viewport.logical_size());
    assert!((drawn.width - whole.width).abs() < 0.01, "{drawn:?}");
    assert!((drawn.height - whole.height).abs() < 0.01, "{drawn:?}");
}

#[test]
fn a_view_the_gpu_draws_stays_as_it_is() {
    let viewport = Viewport::with_physical_size(Size::new(8192, 8192), 2.0);
    assert!(viewport.within(8192).is_none());
    // A sliver keeps both of its sides.
    assert_eq!(
        Viewport::size_within(Size::new(1, 100_000), 8192),
        Size::new(1, 8192)
    );
}
