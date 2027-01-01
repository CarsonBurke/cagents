use crate::core::Size;
use crate::image::atlas::allocator;

#[derive(Debug)]
pub enum Allocation {
    Partial {
        layer: usize,
        region: allocator::Region,
        atlas_size: u32,
    },
    Full {
        layer: usize,
        size: u32,
    },
    Dedicated {
        width: u32,
        height: u32,
    },
}

impl Allocation {
    pub fn position(&self) -> (u32, u32) {
        match self {
            Allocation::Partial { region, .. } => region.position(),
            Allocation::Full { .. } | Allocation::Dedicated { .. } => (0, 0),
        }
    }

    pub fn size(&self) -> Size<u32> {
        match self {
            Allocation::Partial { region, .. } => region.size(),
            Allocation::Full { size, .. } => Size::new(*size, *size),
            Allocation::Dedicated { width, height } => {
                Size::new(*width, *height)
            }
        }
    }

    pub fn padding(&self) -> Size<u32> {
        match self {
            Allocation::Partial { region, .. } => region.padding(),
            Allocation::Full { .. } | Allocation::Dedicated { .. } => {
                Size::new(0, 0)
            }
        }
    }

    pub fn layer(&self) -> usize {
        match self {
            Allocation::Partial { layer, .. } => *layer,
            Allocation::Full { layer, .. } => *layer,
            Allocation::Dedicated { .. } => 0,
        }
    }

    pub fn uv_rect(&self) -> ([f32; 2], [f32; 2]) {
        match self {
            Allocation::Partial {
                region, atlas_size, ..
            } => {
                let (x, y) = region.position();
                let Size { width, height } = region.size();
                let atlas_size = *atlas_size as f32;
                (
                    [x as f32 / atlas_size, y as f32 / atlas_size],
                    [width as f32 / atlas_size, height as f32 / atlas_size],
                )
            }
            Allocation::Full { .. } | Allocation::Dedicated { .. } => {
                ([0.0, 0.0], [1.0, 1.0])
            }
        }
    }
}
