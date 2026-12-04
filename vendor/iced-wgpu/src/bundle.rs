use crate::core::Rectangle;
use crate::{Layer, Renderer, Viewport, text};
use std::ops::Range;

// Executing a bundle still tracks its resources and emits its draws. Leave
// small runs inline, where another bundle would add nearly as much work.
const MIN_DRAWS: usize = 4;

#[derive(Clone, Copy, Default)]
pub struct Batches {
    pub quad: usize,
    pub image: usize,
    pub text: usize,
}

impl Batches {
    fn advance(&mut self, layer: &Layer) {
        self.quad += usize::from(!layer.quads.is_empty());
        self.image += usize::from(!layer.images.is_empty());
        self.text += layer
            .text
            .iter()
            .filter(|item| matches!(item, text::Item::Group { .. }))
            .count();
    }
}

pub struct Run {
    pub layers: Range<usize>,
    pub scissor: Rectangle<u32>,
    pub next: Batches,
    pub commands: wgpu::RenderBundle,
}

struct Candidate {
    start: usize,
    scissor: Rectangle<u32>,
    batches: Batches,
    draws: usize,
}

pub fn record(renderer: &Renderer, viewport: &Viewport) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut candidate: Option<Candidate> = None;
    let mut batches = Batches::default();
    let layers = renderer.layers.as_slice();
    let target =
        Rectangle::<f32>::from(Rectangle::with_size(viewport.physical_size()));
    let scale = viewport.scale_factor() as f32;

    let mut finish = |candidate: Candidate, end, next| {
        if candidate.draws >= MIN_DRAWS {
            runs.push(record_run(
                renderer, candidate, end, next, target, scale,
            ));
        }
    };

    for (index, layer) in layers.iter().enumerate() {
        let Some(scissor) = target
            .intersection(&(layer.bounds * scale))
            .and_then(Rectangle::snap)
        else {
            continue;
        };

        if layer.is_empty() {
            continue;
        }

        let stable = layer.triangles.is_empty()
            && layer.primitives.is_empty()
            && !layer.has_animated_images();

        if let Some(run) =
            candidate.take_if(|run| !stable || run.scissor != scissor)
        {
            finish(run, index, batches);
        }

        if stable {
            let run = candidate.get_or_insert(Candidate {
                start: index,
                scissor,
                batches,
                draws: 0,
            });

            run.draws += layer.quads.draw_count() + layer.text.len();
            #[cfg(any(feature = "svg", feature = "image"))]
            if !layer.images.is_empty() {
                run.draws += renderer.image.draw_count(batches.image);
            }
        }

        batches.advance(layer);
    }

    if let Some(candidate) = candidate {
        finish(candidate, layers.len(), batches);
    }

    log::trace!("recorded {} bundles for retained layers", runs.len());
    runs
}

fn record_run(
    renderer: &Renderer,
    candidate: Candidate,
    end: usize,
    next: Batches,
    target: Rectangle,
    scale: f32,
) -> Run {
    let mut encoder = renderer.engine.device.create_render_bundle_encoder(
        &wgpu::RenderBundleEncoderDescriptor {
            color_formats: &[Some(renderer.engine.format)],
            sample_count: 1,
            ..Default::default()
        },
    );

    let layers = candidate.start..end;
    let mut batches = candidate.batches;
    let atlas = renderer.engine.text_pipeline.atlas();

    for layer in &renderer.layers.as_slice()[layers.clone()] {
        // Skip the same clipped-out/empty layers that never took a batch.
        let Some(scissor) = target
            .intersection(&(layer.bounds * scale))
            .and_then(Rectangle::snap)
        else {
            continue;
        };
        debug_assert!(layer.is_empty() || scissor == candidate.scissor);
        if !layer.quads.is_empty() {
            renderer.quad.encode(
                &renderer.engine.quad_pipeline,
                batches.quad,
                &layer.quads,
                &mut encoder,
            );
            batches.quad += 1;
        }
        #[cfg(any(feature = "svg", feature = "image"))]
        if !layer.images.is_empty() {
            renderer.image.encode(
                &renderer.engine.image_pipeline,
                batches.image,
                &mut encoder,
            );
            batches.image += 1;
        }
        if !layer.text.is_empty() {
            batches.text += renderer.text.record(
                &atlas,
                &renderer.text_viewport,
                batches.text,
                &layer.text,
                &mut encoder,
            );
        }
    }

    Run {
        layers,
        scissor: candidate.scissor,
        next,
        commands: encoder.finish(&wgpu::RenderBundleDescriptor::default()),
    }
}

#[cfg(all(test, feature = "svg"))]
mod tests;
