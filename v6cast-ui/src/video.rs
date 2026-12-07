//! Pictures inside the interface: the video renderer of `v6cast-media`
//! draws through an egui paint callback, so the picture sits where egui puts
//! it and the controls are drawn over it.
//!
//! There are two layers, each with its own renderer and last picture: the
//! host being watched ([`Layer::Watch`]) and the preview of what this
//! computer shares ([`Layer::Preview`]). The renderers live in egui-wgpu's
//! callback resources. The window uploads each new picture there
//! ([`upload`]); the interface only places the shape ([`shape`]).

use egui::Rect;
use egui_wgpu::{CallbackResources, CallbackTrait};
use v6cast_media::{Renderer, Viewport, YuvFrame};

/// Which picture a shape draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// The host being watched.
    Watch,
    /// What this computer sends while it shares.
    Preview,
}

/// The video renderers, kept with egui-wgpu's callback resources.
pub struct VideoLayers {
    watch: Renderer,
    preview: Renderer,
}

impl VideoLayers {
    fn get(&self, layer: Layer) -> &Renderer {
        match layer {
            Layer::Watch => &self.watch,
            Layer::Preview => &self.preview,
        }
    }

    fn get_mut(&mut self, layer: Layer) -> &mut Renderer {
        match layer {
            Layer::Watch => &mut self.watch,
            Layer::Preview => &mut self.preview,
        }
    }
}

/// Adds the video renderers to egui's: they draw into the same targets, of
/// `format` (not sRGB).
pub fn install(
    egui: &mut egui_wgpu::Renderer,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
) {
    let renderer = || Renderer::new(device.clone(), queue.clone(), format);
    egui.callback_resources.insert(VideoLayers {
        watch: renderer(),
        preview: renderer(),
    });
}

/// Uploads a new picture to `layer`; it is drawn from the next frame on.
pub fn upload(resources: &mut CallbackResources, layer: Layer, frame: &YuvFrame) {
    if let Some(layers) = resources.get_mut::<VideoLayers>() {
        layers.get_mut(layer).upload(frame);
    }
}

/// Forgets the picture of `layer`, so the next session does not start on
/// the last one of the previous.
pub fn clear(resources: &mut CallbackResources, layer: Layer) {
    if let Some(layers) = resources.get_mut::<VideoLayers>() {
        layers.get_mut(layer).clear();
    }
}

/// A shape that draws the last picture of `layer` inside `rect`, centred
/// with its aspect ratio kept. The rest of `rect` is left as it is: fill it
/// first.
pub fn shape(rect: Rect, layer: Layer) -> egui::Shape {
    egui_wgpu::Callback::new_paint_callback(rect, Picture(layer)).into()
}

struct Picture(Layer);

impl CallbackTrait for Picture {
    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let Some(layers) = resources.get::<VideoLayers>() else {
            return;
        };
        let area = info.viewport_in_pixels();
        let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
            u32::try_from(area.left_px),
            u32::try_from(area.top_px),
            u32::try_from(area.width_px),
            u32::try_from(area.height_px),
        ) else {
            return;
        };
        layers.get(self.0).draw(
            pass,
            Viewport {
                x,
                y,
                width,
                height,
            },
        );
    }
}
