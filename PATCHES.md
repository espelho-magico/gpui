# Patches

The Espelho Mágico fork of GPUI: the `gpui-pre` 0.3.15 snapshot that GPUI Kit 0.12.0 pins
(zed@a36d485, `gpui-pre/` and `gpui-pre-windows/` here), with the patches below on top, one
commit each. Apps use it through `[patch.crates-io]`. The first commit is the unmodified crates.io
sources, so `git diff <first commit>` shows everything the fork changes.

## 1. Video surfaces on Windows: Direct3D 11 NV12 textures

Shows video frames that a hardware decoder leaves in GPU memory, without copying them through the
CPU. On Windows, `surface()` didn't exist and `draw_surfaces` drew nothing. Three commits, meant to
become one upstream pull request:

1. **gpui: a Direct3D 11 NV12 surface source on Windows** (`gpui-pre`)
   - `SurfaceSource::D3D11Texture(D3D11Texture)` and `surface()` on Windows.
   - `D3D11Texture::nv12(texture)` checks the texture (NV12, one mip level and array slice, one
     sample, `D3D11_BIND_SHADER_RESOURCE`). `with_visible_size` shows only the top-left part of a
     padded decoder texture (1920x1080 in 1920x1088), and `with_color_space` takes a
     `YuvColorSpace` (BT.709 or BT.601, limited or full range; BT.709 limited by default).
   - `Window::paint_surface(bounds, image_bounds, corner_radii, texture)` on Windows, and
     `PaintSurface` gains the corner radii, the opacity, the texture and the texture area to draw.
     The element honors `.object_fit()`, `.rounded_*()` (on the visible part of the picture, as
     `img` does) and `.opacity()`.
   - Why: the scene needs to carry a GPU texture on Windows, as it carries a `CVPixelBuffer` on
     macOS.

2. **gpui_windows: share the Direct3D device with video decoders** (`gpui-pre-windows`)
   - The device is created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`, and without it if the driver
     refuses, so a Media Foundation (DXVA) decoder can use GPUI's own device and its textures need
     no cross-device sharing.
   - Multithread protection (`ID3D11Multithread::SetMultithreadProtected`) is turned on, since the
     decoder and upload threads use the device's immediate context.
   - `gpui_windows::current_d3d11_device() -> Option<(ID3D11Device, u64)>` returns the device and
     a generation that increases whenever GPUI replaces the device (device loss, headless), and
     `d3d11_device_generation() -> u64` reads the generation without a lock.

3. **gpui_windows: draw NV12 surfaces** (`gpui-pre-windows`)
   - `draw_surfaces` draws each surface with a new `surface` pipeline: the luma plane through an
     `R8_UNORM` view and the chroma plane through an `R8G8_UNORM` view of the same texture,
     converted to RGB by a BT.709/BT.601, limited/full range matrix in the fragment shader.
   - Clipped by the content mask, rounded corners by the quad SDF, opacity, and the fixed depth of
     its batch, so later opaque quads still cover it.
   - Samples through a new clamping sampler, clamped to half a texel inside the visible area of
     each plane, so filtering never shows a decoder's padding rows or wraps around an edge.
   - Views are cached per texture (an entry keeps its texture alive, so its address can't be
     reused), dropped 120 drawn frames after their last use, and all at once when a frame has no
     surfaces.
   - Textures from another device (after a device loss) are skipped and logged once. A device that
     can't sample NV12 skips surfaces, logged once, as is a feature level below 11.0.
   - Release builds compile the new shader module with fxc in `build.rs`, like the others.

Upstream: on Windows, Zed's screen sharing converts each frame to RGB on the CPU and uploads it
again. This patch is the Windows counterpart of the macOS `CVPixelBuffer` surface, meant to be
offered as a pull request once the new GPUI repository accepts them.

How it was tested: `provas/p1-superficie` in the app-rust repository (two 1080p60 NV12 streams,
rounded corners, a picture-in-picture, overlays, opacity, a second window with the same texture,
a texture from another device, checked pixel by pixel), plus `test_yuv_to_rgb_transform`.

## 2. Window placement and DPI changes on Windows (`gpui-pre-windows`)

Three fixes for windows with a hidden title bar (`appears_transparent`), found by the app-rust
proof `provas/p3-janelas` on a 100% monitor and a 150% laptop panel. One commit:

1. **Windows open 4 px too high.** `calculate_window_rect` and `calculate_client_rect` split the
   border height evenly between top and bottom, but with the title bar hidden there is no top
   border (`handle_calc_client_size` keeps the top), so all 8 px are at the bottom. A window asked
   at y=60 had its client area at y=56. `WindowBorderOffset` now also measures the left and top
   offsets (`ClientToScreen`), and both functions use them. The same split was wrong with the system
   title bar, where the top border is the whole caption.
2. **Wrong minimum size after a DPI change.** `handle_dpi_changed_msg` measured the border before
   `SetWindowPos`, still with the old DPI's frame, so `WM_GETMINMAXINFO` held the window to
   1344x957 instead of 1350x960 (900x640 logical at 150%) until the next change. It now measures
   after `SetWindowPos` (with `SWP_FRAMECHANGED`); maximized, it uses the restored window's frame.
3. **The logical size drifting on a DPI change.** Without `WM_GETDPISCALEDSIZE`, Windows scales the
   whole window rect, invisible resize frame included: a 1200x800 client at 100% became 1802x1201
   at 150% (1201.33x800.67 logical). The new handler keeps the logical client size and adds the
   frame at the new DPI: 1800x1200.

Not changed: a maximized window that changes DPI gets the work area as its window rect. On paper
that leaves the client area too small, but in both tests (moving a maximized window across
monitors, and sending it `WM_DPICHANGED`) Windows kept the right maximized rect.

How it was tested: `provas/p3-janelas` passes 78 of 78 checks with this patch and 73 without it
(placement, minimum size and size across the DPI change).
