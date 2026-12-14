use crate::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, ObjectFit,
    Pixels, Style, StyleRefinement, Styled, Window,
};
#[cfg(target_os = "windows")]
use crate::{DevicePixels, Size, size};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_foundation::CFRetained;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};
use refineable::Refineable;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::{
    Direct3D11::{D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
    Dxgi::Common::DXGI_FORMAT_NV12,
};

/// A source of a surface's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceSource {
    /// A CoreVideo image buffer
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Surface(CFRetained<CVPixelBuffer>),
    /// A Direct3D 11 texture, such as a frame from a hardware video decoder.
    #[cfg(target_os = "windows")]
    D3D11Texture(D3D11Texture),
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<CFRetained<CVPixelBuffer>> for SurfaceSource {
    fn from(value: CFRetained<CVPixelBuffer>) -> Self {
        SurfaceSource::Surface(value)
    }
}

#[cfg(target_os = "windows")]
impl From<D3D11Texture> for SurfaceSource {
    fn from(value: D3D11Texture) -> Self {
        SurfaceSource::D3D11Texture(value)
    }
}

/// A Direct3D 11 texture for a [`Surface`] to show, such as a frame from a hardware video
/// decoder.
///
/// The texture must be created on the device GPUI renders with (`current_d3d11_device` in
/// `gpui_windows`). When GPUI replaces that device, after a device loss, surfaces with textures
/// from the earlier device aren't drawn until they get textures from the new one.
///
/// The texture may be written while it's shown, through that device's immediate context, for
/// example by copying a newly decoded frame into it: Direct3D runs the write after the draws
/// already submitted, so each window shows either the earlier or the later contents, never a mix.
/// Notify the view to draw the later ones, or, with [`Self::with_own_visual`], present them.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct D3D11Texture {
    texture: ID3D11Texture2D,
    texture_size: Size<DevicePixels>,
    visible_size: Size<DevicePixels>,
    color_space: YuvColorSpace,
    own_visual: bool,
}

#[cfg(target_os = "windows")]
impl D3D11Texture {
    /// Wraps a `DXGI_FORMAT_NV12` texture that has one mip level, one array slice and no
    /// multisampling, and that was created with `D3D11_BIND_SHADER_RESOURCE`. The whole texture
    /// is shown, as BT.709 limited range video, unless [`Self::with_visible_size`] and
    /// [`Self::with_color_space`] say otherwise.
    pub fn nv12(texture: ID3D11Texture2D) -> anyhow::Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` is valid for writes of a texture description.
        unsafe { texture.GetDesc(&mut desc) };
        anyhow::ensure!(
            desc.Format == DXGI_FORMAT_NV12,
            "a surface texture must be NV12, not {:?}",
            desc.Format
        );
        anyhow::ensure!(
            desc.MipLevels == 1 && desc.ArraySize == 1 && desc.SampleDesc.Count == 1,
            "a surface texture must have one mip level, one array slice and one sample, not {}, {} and {}",
            desc.MipLevels,
            desc.ArraySize,
            desc.SampleDesc.Count
        );
        anyhow::ensure!(
            desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0,
            "a surface texture must be created with D3D11_BIND_SHADER_RESOURCE"
        );
        let texture_size = size(
            DevicePixels(desc.Width as i32),
            DevicePixels(desc.Height as i32),
        );
        Ok(Self {
            texture,
            texture_size,
            visible_size: texture_size,
            color_space: YuvColorSpace::default(),
            own_visual: false,
        })
    }

    /// Shows only the top-left `visible_size` of the texture, clamped to its size. Video
    /// decoders pad their textures: a 1920x1080 picture is often decoded into a 1920x1088
    /// texture.
    pub fn with_visible_size(mut self, visible_size: Size<DevicePixels>) -> Self {
        self.visible_size = size(
            visible_size
                .width
                .clamp(DevicePixels(1), self.texture_size.width),
            visible_size
                .height
                .clamp(DevicePixels(1), self.texture_size.height),
        );
        self
    }

    /// Sets how the texture's YUV samples convert to RGB.
    pub fn with_color_space(mut self, color_space: YuvColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Shows the texture in a DirectComposition visual of its own, beneath the window's content,
    /// where the window can (it uses DirectComposition, and the device's video processor converts
    /// NV12), and in the scene otherwise. The window draws a transparent hole where the surface
    /// is, and whatever it draws over the surface composes on top.
    ///
    /// The video processor that fills the visual reads only textures created with
    /// `D3D11_BIND_DECODER` or `D3D11_BIND_RENDER_TARGET` (besides the `D3D11_BIND_SHADER_RESOURCE`
    /// every surface needs); others stay in the scene.
    ///
    /// New contents of the texture then reach the screen without drawing the window: write them,
    /// and call `gpui_windows::present_d3d11_surface` with the texture, which says whether the
    /// texture is drawn in some window's scene, whose view must be notified. Drawing the window
    /// alone doesn't show new contents in the visual. Meant for video, where each frame would
    /// otherwise redraw and present the whole window, and the desktop compositor compose it again.
    pub fn with_own_visual(mut self, own_visual: bool) -> Self {
        self.own_visual = own_visual;
        self
    }

    /// The texture.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// The size of the texture, in texels.
    pub fn texture_size(&self) -> Size<DevicePixels> {
        self.texture_size
    }

    /// The size of the part of the texture that is shown, from its top-left corner.
    pub fn visible_size(&self) -> Size<DevicePixels> {
        self.visible_size
    }

    /// How the texture's YUV samples convert to RGB.
    pub fn color_space(&self) -> YuvColorSpace {
        self.color_space
    }

    /// Whether the texture asks for a visual of its own; see [`Self::with_own_visual`].
    pub fn own_visual(&self) -> bool {
        self.own_visual
    }
}

/// How a YUV video frame's samples convert to RGB. The default, BT.709 in limited range, is how
/// HD video is usually encoded.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct YuvColorSpace {
    /// The matrix that converts Y'CbCr to R'G'B'.
    pub matrix: YuvMatrix,
    /// The range of the samples.
    pub range: YuvRange,
}

/// The matrix that converts a video frame's Y'CbCr samples to R'G'B'.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum YuvMatrix {
    /// ITU-R BT.709, used by HD video.
    #[default]
    Bt709,
    /// ITU-R BT.601, used by SD video.
    Bt601,
}

/// The range of a video frame's 8-bit samples.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum YuvRange {
    /// Luma from 16 to 235 and chroma from 16 to 240, as most video is encoded.
    #[default]
    Limited,
    /// Every sample from 0 to 255, as in JPEG images.
    Full,
}

/// A surface element.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    style: StyleRefinement,
}

/// Create a new surface element.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "windows"))]
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the image.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios", target_os = "windows")),
            allow(unused_variables)
        )]
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios", target_os = "windows")),
            allow(unused_variables)
        )]
        window: &mut Window,
        _: &mut App,
    ) {
        match &self.source {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            SurfaceSource::Surface(surface) => {
                let size = crate::size(
                    CVPixelBufferGetWidth(surface).into(),
                    CVPixelBufferGetHeight(surface).into(),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                // TODO: Add support for corner_radii
                window.paint_surface(new_bounds, surface.clone());
            }
            #[cfg(target_os = "windows")]
            SurfaceSource::D3D11Texture(texture) => {
                let mut style = Style::default();
                style.refine(&self.style);
                let image_bounds = self.object_fit.get_bounds(bounds, texture.visible_size());
                let corner_radii = style.corner_radii.to_pixels(window.rem_size());
                window.with_element_opacity(style.opacity, |window| {
                    window.paint_surface(bounds, image_bounds, corner_radii, texture.clone());
                });
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
