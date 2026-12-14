//! Surfaces in their own DirectComposition visuals, beneath the window's content.
//!
//! A window that shows a video redraws and presents its whole swap chain for every video frame, and
//! the desktop compositor then composes the whole window again. Chromium avoids both by giving the
//! video its own swap chain beneath the page (an "underlay"): a new frame presents only the video's
//! swap chain, and the page shows through a transparent hole where the video is.
//!
//! This does the same for the [`PaintSurface`]s whose texture asks for it
//! (`D3D11Texture::with_own_visual`), on windows that use DirectComposition:
//! - each surface in the scene gets a visual beneath the window's content visual, with a swap chain
//!   the size of the surface on screen, into which the video processor scales and converts the
//!   surface's NV12 texture (`VideoProcessorBlt`, with the surface's color space);
//! - the renderer draws the surface as a hole: it multiplies whatever the scene drew beneath it by
//!   one minus the surface's coverage (its rounded corners) times its opacity, so the visual shows
//!   through exactly as much as the surface would have covered, and what the scene draws over it
//!   composes on top as before;
//! - the visual's offset, clip and order change only when the window draws, and are committed with
//!   the content's present;
//! - [`present_d3d11_surface`] shows new contents of a texture from any thread, without drawing the
//!   windows that show it.
//!
//! A surface over another surface's visual (a picture-in-picture over a full-screen video) can't
//! rely on the content beneath it, which is the hole of the other surface: its visual clips its own
//! rounded corners and applies its opacity.
//!
//! A surface stays in the scene when the window has no DirectComposition, when the device can't
//! convert NV12 with the video processor, or when its texture belongs to another device.

use std::sync::{Arc, LazyLock, Weak};

use anyhow::{Context as _, Result};
use collections::FxHashMap;
use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

use crate::{SafeHwnd, is_window_presentable};
use gpui::{PaintSurface, ScaledPixels, YuvColorSpace, YuvMatrix, YuvRange};
use gpui_util::ResultExt;

/// The places that show each texture, by its address: a visual, or a window's scene.
static PLACES: LazyLock<Mutex<FxHashMap<usize, Vec<Weak<Mutex<Place>>>>>> =
    LazyLock::new(Default::default);

/// Shows the current contents of `texture` in every window that draws it with [`gpui::surface`] in
/// a visual of its own, without drawing those windows, from any thread. Write the new contents
/// first, through the immediate context of GPUI's device.
///
/// Returns whether that showed the texture everywhere it's drawn: `false` when no window has drawn
/// it yet, or one draws it in its scene (see the module documentation). Then notify the views that
/// show the texture, so their windows draw it.
///
/// Windows that are hidden or minimized aren't presented to; they show the texture's contents as
/// soon as it is presented again after they're shown.
pub fn present_d3d11_surface(texture: &ID3D11Texture2D) -> bool {
    let places: Vec<Arc<Mutex<Place>>> = {
        let mut all = PLACES.lock();
        let key = texture.as_raw() as usize;
        let Some(list) = all.get_mut(&key) else {
            return false;
        };
        list.retain(|place| place.strong_count() > 0);
        let places = list.iter().filter_map(Weak::upgrade).collect::<Vec<_>>();
        if places.is_empty() {
            all.remove(&key);
        }
        places
    };
    if places.is_empty() {
        return false;
    }
    let mut everywhere = true;
    for place in places {
        let mut place = place.lock();
        let hwnd = place.hwnd.as_raw();
        match &mut place.kind {
            PlaceKind::Scene => everywhere = false,
            PlaceKind::Visual(chain) => {
                if is_window_presentable(hwnd) {
                    let presented = chain.present();
                    if presented.log_err_once(&mut chain.reported).is_none() {
                        // The window draws, and its next draw moves the surface to the scene.
                        chain.broken = true;
                        everywhere = false;
                    }
                } else {
                    chain.stale = true;
                }
            }
        }
    }
    everywhere
}

/// Where a surface of a window is shown.
struct Place {
    hwnd: SafeHwnd,
    kind: PlaceKind,
}

enum PlaceKind {
    /// In the window's scene: the window draws to show new contents.
    Scene,
    /// In a visual of its own.
    Visual(SurfaceChain),
}

/// The swap chain of a surface's visual, and what fills it.
struct SurfaceChain {
    video: Arc<VideoDevice>,
    /// Keeps the texture alive, so that no other texture can take its address while it's a key of
    /// [`PLACES`].
    texture: ID3D11Texture2D,
    texture_size: (u32, u32),
    swap_chain: IDXGISwapChain1,
    /// The size of the swap chain, which is the surface's size on screen.
    size: (u32, u32),
    /// The part of the texture to show, in texels.
    source: RECT,
    color_space: YuvColorSpace,
    processor: Option<Processor>,
    /// The contents haven't been presented since the swap chain changed, or since a present was
    /// skipped because the window was hidden.
    stale: bool,
    /// Whether a failure was logged already.
    reported: bool,
    /// Presenting failed: the surface goes back to the scene at the window's next draw.
    broken: bool,
}

/// A video processor for one input and output size, and its views.
struct Processor {
    _enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: ID3D11VideoProcessorInputView,
    output: ID3D11VideoProcessorOutputView,
    texture_size: (u32, u32),
    size: (u32, u32),
    source: RECT,
    color_space: YuvColorSpace,
}

impl SurfaceChain {
    fn new(
        video: Arc<VideoDevice>,
        factory: &IDXGIFactory6,
        texture: &ID3D11Texture2D,
        size: (u32, u32),
        source: RECT,
        color_space: YuvColorSpace,
    ) -> Result<Self> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: SURFACE_BUFFER_COUNT,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            // Video is opaque; the hole in the content decides how much of it shows.
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let swap_chain =
            unsafe { factory.CreateSwapChainForComposition(&video.device, &desc, None) }
                .context("Creating the swap chain of a surface")?;
        Ok(Self {
            video,
            texture: texture.clone(),
            texture_size: texture_size(texture),
            swap_chain,
            size,
            source,
            color_space,
            processor: None,
            stale: true,
            reported: false,
            broken: false,
        })
    }

    /// Makes the swap chain `size`, and the processor show `source` of the texture in it.
    fn update(&mut self, size: (u32, u32), source: RECT, color_space: YuvColorSpace) -> Result<()> {
        if size != self.size {
            // The views hold the buffers, which `ResizeBuffers` needs released.
            self.processor = None;
            unsafe {
                self.swap_chain.ResizeBuffers(
                    SURFACE_BUFFER_COUNT,
                    size.0,
                    size.1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
            .context("Resizing the swap chain of a surface")?;
            self.size = size;
            self.stale = true;
        }
        if source != self.source || color_space != self.color_space {
            self.source = source;
            self.color_space = color_space;
            self.stale = true;
        }
        Ok(())
    }

    /// Converts the texture into the swap chain and presents it.
    fn present(&mut self) -> Result<()> {
        let processor = match self.processor.take() {
            Some(processor)
                if processor.size == self.size && processor.texture_size == self.texture_size =>
            {
                processor
            }
            _ => self.video.processor(
                &self.texture,
                self.texture_size,
                &self.swap_chain,
                self.size,
            )?,
        };
        let processor = self.processor.insert(processor);
        if processor.source != self.source || processor.color_space != self.color_space {
            self.video
                .configure(processor, self.source, self.color_space);
        }
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(processor.input.clone())),
            ..Default::default()
        };
        let mut streams = [stream];
        let blitted = unsafe {
            self.video.context.VideoProcessorBlt(
                &processor.processor,
                &processor.output,
                0,
                &streams,
            )
        };
        unsafe { std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        blitted.context("Converting a surface with the video processor")?;
        unsafe { self.swap_chain.Present(0, DXGI_PRESENT(0)) }
            .ok()
            .context("Presenting the swap chain of a surface")?;
        self.stale = false;
        Ok(())
    }
}

/// Two buffers: one on screen, one being filled. Frames are presented at most once per vblank.
const SURFACE_BUFFER_COUNT: u32 = 2;

/// The bind flags with which a texture can be a video processor's input (besides none at all, which
/// a texture that surfaces show can't have: they need `D3D11_BIND_SHADER_RESOURCE`).
const VIDEO_PROCESSOR_INPUT_BINDS: u32 = (D3D11_BIND_DECODER.0
    | D3D11_BIND_RENDER_TARGET.0
    | D3D11_BIND_UNORDERED_ACCESS.0
    | D3D11_BIND_VIDEO_ENCODER.0) as u32;

fn texture_bind_flags(texture: &ID3D11Texture2D) -> u32 {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    desc.BindFlags
}

fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// The video interfaces of GPUI's device.
pub(crate) struct VideoDevice {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    context1: Option<ID3D11VideoContext1>,
}

impl VideoDevice {
    /// The video interfaces of `device`, if its video processor converts NV12 to BGRA. Logs why
    /// not otherwise.
    pub(crate) fn new(
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) -> Option<Arc<Self>> {
        match Self::try_new(device, device_context) {
            Ok(video) => Some(Arc::new(video)),
            Err(error) => {
                log::info!("Surfaces stay in the scene, without visuals of their own: {error:#}");
                None
            }
        }
    }

    fn try_new(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Result<Self> {
        let video_device: ID3D11VideoDevice =
            device.cast().context("the device has no video support")?;
        let context: ID3D11VideoContext = device_context
            .cast()
            .context("the device context has no video support")?;
        let enumerator = unsafe {
            video_device.CreateVideoProcessorEnumerator(&content_desc((1920, 1080), (1920, 1080)))
        }
        .context("the device has no video processor")?;
        let input = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }.unwrap_or(0);
        let output = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .unwrap_or(0);
        anyhow::ensure!(
            input & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 != 0
                && output & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 != 0,
            "the video processor doesn't convert NV12 to BGRA"
        );
        Ok(Self {
            device: device.clone(),
            video_device,
            context1: context.cast().ok(),
            context,
        })
    }

    /// A processor that scales a `texture_size` texture into the `size` buffers of `swap_chain`.
    fn processor(
        &self,
        texture: &ID3D11Texture2D,
        texture_size: (u32, u32),
        swap_chain: &IDXGISwapChain1,
        size: (u32, u32),
    ) -> Result<Processor> {
        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc(texture_size, size))
        }
        .context("Creating a video processor enumerator")?;
        let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
            .context("Creating a video processor")?;
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                texture,
                &enumerator,
                &input_desc,
                Some(&mut input),
            )
        }
        .context("Creating the video processor's view of a surface texture")?;
        // With the flip model, buffer 0 is always the one being filled.
        let buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }?;
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &buffer,
                &enumerator,
                &output_desc,
                Some(&mut output),
            )
        }
        .context("Creating the video processor's view of a swap chain")?;
        let context = &self.context;
        let target = RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        unsafe {
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // No driver "enhancements": the picture must be the decoded one, as the scene draws it.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
        }
        let mut processor = Processor {
            _enumerator: enumerator,
            processor,
            input: input.context("the video processor returned no input view")?,
            output: output.context("the video processor returned no output view")?,
            texture_size,
            size,
            source: RECT::default(),
            color_space: YuvColorSpace::default(),
        };
        // Configured below with the chain's source and color space; force it.
        processor.source = RECT {
            left: -1,
            ..RECT::default()
        };
        Ok(processor)
    }

    /// Shows `source` of the texture, converted from `color_space`.
    fn configure(&self, processor: &mut Processor, source: RECT, color_space: YuvColorSpace) {
        let context = &self.context;
        unsafe {
            context.VideoProcessorSetStreamSourceRect(&processor.processor, 0, true, Some(&source));
        }
        if let Some(context1) = &self.context1 {
            let input = match (color_space.matrix, color_space.range) {
                (YuvMatrix::Bt709, YuvRange::Limited) => {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                }
                (YuvMatrix::Bt709, YuvRange::Full) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                (YuvMatrix::Bt601, YuvRange::Limited) => {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601
                }
                (YuvMatrix::Bt601, YuvRange::Full) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
            };
            unsafe {
                context1.VideoProcessorSetStreamColorSpace1(&processor.processor, 0, input);
                context1.VideoProcessorSetOutputColorSpace1(
                    &processor.processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
        } else {
            // The bit fields of D3D11_VIDEO_PROCESSOR_COLOR_SPACE: Usage (bit 0), RGB_Range (bit 1,
            // 0 for 0-255), YCbCr_Matrix (bit 2, 1 for BT.709), YCbCr_xvYCC (bit 3) and
            // Nominal_Range (bits 4-5: 1 for 16-235, 2 for 0-255).
            let matrix = match color_space.matrix {
                YuvMatrix::Bt709 => 1 << 2,
                YuvMatrix::Bt601 => 0,
            };
            let range = match color_space.range {
                YuvRange::Limited => 1 << 4,
                YuvRange::Full => 2 << 4,
            };
            let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: matrix | range,
            };
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            unsafe {
                context.VideoProcessorSetStreamColorSpace(&processor.processor, 0, &input);
                context.VideoProcessorSetOutputColorSpace(&processor.processor, &output);
            }
        }
        processor.source = source;
        processor.color_space = color_space;
    }
}

fn content_desc(input: (u32, u32), output: (u32, u32)) -> D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
    let rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: input.0,
        InputHeight: input.1,
        OutputFrameRate: rate,
        OutputWidth: output.0,
        OutputHeight: output.1,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    }
}

/// The window's visual tree: a root without content, the surfaces' visuals in scene order, and the
/// visual with the window's content on top.
pub(crate) struct LayerTree {
    pub(crate) device: IDCompositionDevice,
    pub(crate) root: IDCompositionVisual,
    pub(crate) content: IDCompositionVisual,
}

/// A surface of the last drawn scene, by its texture and how many surfaces with the same texture
/// came before it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LayerKey {
    texture: usize,
    occurrence: u32,
}

struct Layer {
    key: LayerKey,
    place: Arc<Mutex<Place>>,
    visual: Option<LayerVisual>,
    /// Showing it in a visual failed (logged once): it stays in the scene, without trying again at
    /// every draw. A new texture is a new layer.
    failed: bool,
}

struct LayerVisual {
    visual: IDCompositionVisual,
    clip: IDCompositionRectangleClip,
    effect: Option<IDCompositionEffectGroup>,
    geometry: Option<Geometry>,
}

/// Where a visual is and how it's clipped, in device pixels.
#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    origin: (f32, f32),
    /// Left, top, right and bottom, from the origin.
    clip: [f32; 4],
    /// Top left, top right, bottom right and bottom left; zero unless over another visual.
    radii: [f32; 4],
    /// One unless over another visual.
    opacity: f32,
    over_another: bool,
}

/// The surfaces of a window, in their visuals or in its scene.
pub(crate) struct SurfaceLayers {
    hwnd: SafeHwnd,
    video: Option<Arc<VideoDevice>>,
    layers: Vec<Layer>,
    /// The visual tree changed, and needs a commit.
    changed: bool,
    /// A visual was created, and needs adding to the tree.
    restack: bool,
}

impl SurfaceLayers {
    pub(crate) fn new(hwnd: HWND, video: Option<Arc<VideoDevice>>) -> Self {
        Self {
            hwnd: hwnd.into(),
            video,
            layers: Vec::new(),
            changed: false,
            restack: false,
        }
    }

    /// Forgets every surface, as when the device is lost: their swap chains belong to it.
    pub(crate) fn reset(&mut self, video: Option<Arc<VideoDevice>>) {
        self.layers.clear();
        self.video = video;
        self.changed = false;
        self.restack = false;
    }

    /// Matches the surfaces of `scene` with their places, before the scene is rendered, and returns
    /// which surfaces are in visuals of their own (the renderer draws those as holes).
    pub(crate) fn update(
        &mut self,
        surfaces: &[PaintSurface],
        tree: Option<&LayerTree>,
        factory: &IDXGIFactory6,
    ) -> Vec<bool> {
        if surfaces.is_empty() && self.layers.is_empty() {
            return Vec::new();
        }
        let mut old = std::mem::take(&mut self.layers);
        let mut in_visuals = Vec::with_capacity(surfaces.len());
        let mut occurrences = FxHashMap::<usize, u32>::default();
        // The visible areas of the surfaces in visuals so far, to tell when one is over another.
        let mut beneath: Vec<[f32; 4]> = Vec::new();
        let old_order = old
            .iter()
            .filter(|layer| layer.visual.is_some())
            .map(|layer| layer.key)
            .collect::<Vec<_>>();
        for surface in surfaces {
            let texture = surface.texture.texture();
            let address = texture.as_raw() as usize;
            let occurrence = occurrences.entry(address).or_default();
            let key = LayerKey {
                texture: address,
                occurrence: *occurrence,
            };
            *occurrence += 1;
            let mut layer = match old.iter().position(|layer| layer.key == key) {
                Some(index) => old.swap_remove(index),
                None => self.new_layer(key),
            };
            let video = self.video.as_ref().filter(|video| {
                surface.texture.own_visual()
                    && tree.is_some()
                    && texture_device_is(texture, &video.device)
            });
            let shown = match (video.cloned(), tree) {
                (Some(video), Some(tree)) if !layer.failed => {
                    let shown = self.show_in_visual(
                        &mut layer,
                        surface,
                        &video,
                        tree,
                        factory,
                        &mut beneath,
                    );
                    if let Err(error) = &shown {
                        log::warn!("A surface stays in the scene: {error:#}");
                        layer.failed = true;
                    }
                    shown.is_ok()
                }
                _ => false,
            };
            if !shown {
                self.show_in_scene(&mut layer);
            }
            in_visuals.push(shown);
            self.layers.push(layer);
        }
        // The visuals of the surfaces that left the scene leave the tree with the restack below.
        drop(old);
        let order = self
            .layers
            .iter()
            .filter(|layer| layer.visual.is_some())
            .map(|layer| layer.key)
            .collect::<Vec<_>>();
        if let Some(tree) = tree
            && (order != old_order || self.restack)
        {
            self.restack(tree).log_err();
        }
        self.restack = false;
        in_visuals
    }

    /// Commits the visuals' changes, after the window's content was presented.
    pub(crate) fn commit(&mut self, tree: Option<&LayerTree>) {
        if std::mem::take(&mut self.changed)
            && let Some(tree) = tree
        {
            unsafe { tree.device.Commit() }.log_err();
        }
    }

    fn new_layer(&self, key: LayerKey) -> Layer {
        let place = Arc::new(Mutex::new(Place {
            hwnd: self.hwnd,
            kind: PlaceKind::Scene,
        }));
        let mut all = PLACES.lock();
        let list = all.entry(key.texture).or_default();
        list.retain(|place| place.strong_count() > 0);
        list.push(Arc::downgrade(&place));
        drop(all);
        Layer {
            key,
            place,
            visual: None,
            failed: false,
        }
    }

    fn show_in_scene(&mut self, layer: &mut Layer) {
        layer.place.lock().kind = PlaceKind::Scene;
        // Its visual leaves the tree with the restack.
        if layer.visual.take().is_some() {
            self.restack = true;
        }
    }

    fn show_in_visual(
        &mut self,
        layer: &mut Layer,
        surface: &PaintSurface,
        video: &Arc<VideoDevice>,
        tree: &LayerTree,
        factory: &IDXGIFactory6,
        beneath: &mut Vec<[f32; 4]>,
    ) -> Result<()> {
        let texture = surface.texture.texture();
        anyhow::ensure!(
            texture_bind_flags(texture) & VIDEO_PROCESSOR_INPUT_BINDS != 0,
            "the video processor reads only textures created with D3D11_BIND_DECODER or \
             D3D11_BIND_RENDER_TARGET"
        );
        let bounds = surface.bounds;
        let left = bounds.origin.x.0.round();
        let top = bounds.origin.y.0.round();
        let width = (bounds.size.width.0.round() as u32).max(1);
        let height = (bounds.size.height.0.round() as u32).max(1);
        let size = (width, height);
        let source = source_rect(surface);
        let color_space = surface.texture.color_space();

        // The visible part, in the window and from the origin.
        let mask = surface.content_mask.bounds;
        let visible = [
            mask.origin.x.0.max(left),
            mask.origin.y.0.max(top),
            (mask.origin.x.0 + mask.size.width.0).min(left + width as f32),
            (mask.origin.y.0 + mask.size.height.0).min(top + height as f32),
        ];
        let over_another = beneath.iter().any(|other| overlaps(other, &visible));
        beneath.push(visible);
        let corner = |radius: ScaledPixels| if over_another { radius.0 } else { 0. };
        let radii = surface.corner_radii;
        let geometry = Geometry {
            origin: (left, top),
            clip: [
                visible[0] - left,
                visible[1] - top,
                (visible[2] - left).max(visible[0] - left),
                (visible[3] - top).max(visible[1] - top),
            ],
            radii: [
                corner(radii.top_left),
                corner(radii.top_right),
                corner(radii.bottom_right),
                corner(radii.bottom_left),
            ],
            opacity: if over_another { surface.opacity } else { 1. },
            over_another,
        };

        let mut place = layer.place.lock();
        let reused = match &mut place.kind {
            PlaceKind::Visual(chain) if Arc::ptr_eq(&chain.video, video) => {
                anyhow::ensure!(!chain.broken, "presenting its swap chain failed");
                chain.update(size, source, color_space)?;
                true
            }
            _ => false,
        };
        if !reused {
            let chain =
                SurfaceChain::new(video.clone(), factory, texture, size, source, color_space)?;
            place.kind = PlaceKind::Visual(chain);
            // A new visual for the new swap chain; the old one leaves the tree with the restack.
            if layer.visual.take().is_some() {
                self.restack = true;
            }
        }
        let PlaceKind::Visual(chain) = &mut place.kind else {
            unreachable!()
        };
        if layer.visual.is_none() {
            let visual = unsafe { tree.device.CreateVisual() }?;
            let clip = unsafe { tree.device.CreateRectangleClip() }?;
            unsafe {
                visual.SetContent(&chain.swap_chain)?;
                visual.SetClip(&clip)?;
            }
            layer.visual = Some(LayerVisual {
                visual,
                clip,
                effect: None,
                geometry: None,
            });
            self.restack = true;
        }
        if chain.stale && is_window_presentable(self.hwnd.as_raw()) {
            chain.present()?;
        }
        drop(place);
        let visual = layer.visual.as_mut().unwrap();
        if visual.geometry != Some(geometry) {
            apply_geometry(visual, &geometry, &tree.device)?;
            visual.geometry = Some(geometry);
            self.changed = true;
        }
        Ok(())
    }

    /// Puts the surfaces' visuals beneath the content, in scene order.
    fn restack(&mut self, tree: &LayerTree) -> Result<()> {
        unsafe {
            tree.root.RemoveAllVisuals()?;
            for layer in &self.layers {
                if let Some(visual) = &layer.visual {
                    // On top of the ones before it.
                    tree.root.AddVisual(&visual.visual, false, None)?;
                }
            }
            tree.root.AddVisual(&tree.content, false, None)?;
        }
        self.changed = true;
        Ok(())
    }
}

impl Drop for SurfaceLayers {
    fn drop(&mut self) {
        self.layers.clear();
    }
}

fn apply_geometry(
    visual: &mut LayerVisual,
    geometry: &Geometry,
    device: &IDCompositionDevice,
) -> Result<()> {
    let [left, top, right, bottom] = geometry.clip;
    let [top_left, top_right, bottom_right, bottom_left] = geometry.radii;
    unsafe {
        visual.visual.SetOffsetX2(geometry.origin.0)?;
        visual.visual.SetOffsetY2(geometry.origin.1)?;
        let clip = &visual.clip;
        clip.SetLeft2(left)?;
        clip.SetTop2(top)?;
        clip.SetRight2(right)?;
        clip.SetBottom2(bottom)?;
        clip.SetTopLeftRadiusX2(top_left)?;
        clip.SetTopLeftRadiusY2(top_left)?;
        clip.SetTopRightRadiusX2(top_right)?;
        clip.SetTopRightRadiusY2(top_right)?;
        clip.SetBottomRightRadiusX2(bottom_right)?;
        clip.SetBottomRightRadiusY2(bottom_right)?;
        clip.SetBottomLeftRadiusX2(bottom_left)?;
        clip.SetBottomLeftRadiusY2(bottom_left)?;
        // Antialiased rounded corners over another visual; pixel edges otherwise, where the hole
        // in the content does the antialiasing, as the scene would.
        visual.visual.SetBorderMode(if geometry.over_another {
            DCOMPOSITION_BORDER_MODE_SOFT
        } else {
            DCOMPOSITION_BORDER_MODE_HARD
        })?;
        if geometry.opacity < 1. {
            let effect = match &visual.effect {
                Some(effect) => effect.clone(),
                None => {
                    let effect = device.CreateEffectGroup()?;
                    visual.visual.SetEffect(&effect)?;
                    visual.effect = Some(effect.clone());
                    effect
                }
            };
            effect.SetOpacity2(geometry.opacity)?;
        } else if visual.effect.take().is_some() {
            visual.visual.SetEffect(None::<&IDCompositionEffect>)?;
        }
    }
    Ok(())
}

/// The part of the texture `surface` shows, in whole texels.
fn source_rect(surface: &PaintSurface) -> RECT {
    let area = surface.texture_bounds;
    let visible = surface.texture.visible_size();
    let (width, height) = (visible.width.0, visible.height.0);
    let left = (area.origin.x.round() as i32).clamp(0, width - 1);
    let top = (area.origin.y.round() as i32).clamp(0, height - 1);
    let right = ((area.origin.x + area.size.width).round() as i32).clamp(left + 1, width);
    let bottom = ((area.origin.y + area.size.height).round() as i32).clamp(top + 1, height);
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn overlaps(a: &[f32; 4], b: &[f32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn texture_device_is(texture: &ID3D11Texture2D, device: &ID3D11Device) -> bool {
    unsafe { texture.GetDevice() }.is_ok_and(|texture_device| &texture_device == device)
}

trait LogErrOnce<T> {
    /// Logs the error the first time `reported` is false, and sets it.
    fn log_err_once(self, reported: &mut bool) -> Option<T>;
}

impl<T> LogErrOnce<T> for Result<T> {
    fn log_err_once(self, reported: &mut bool) -> Option<T> {
        match self {
            Ok(value) => Some(value),
            Err(error) => {
                if !std::mem::replace(reported, true) {
                    log::warn!("{error:#}");
                }
                None
            }
        }
    }
}
