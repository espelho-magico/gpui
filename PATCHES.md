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

## 3. Surfaces in their own DirectComposition visuals (Windows)

A window that shows video redraws and presents its whole swap chain for every video frame, and the
desktop compositor then composes the whole window again. With two 1080p60 videos in a 1920x1125
window that is 110 presents a second of 2.16 megapixels each: the app's UI thread draws the scene
every time, the GPU driver does its per-present work, and DWM spent twice the CPU and three times
the GPU it spends on Chromium showing the same two videos. Chromium gives each video its own swap
chain beneath the page (an "underlay"), so a new frame presents only the video's swap chain. This
patch does the same, opt-in per surface. One commit:

- **`D3D11Texture::with_own_visual(true)`** (`gpui-pre`) asks for it. Off by default: drawing the
  window no longer shows new contents of such a texture, so the app must present them (below). The
  texture also needs `D3D11_BIND_DECODER` or `D3D11_BIND_RENDER_TARGET`, the binds the video
  processor reads (with only `D3D11_BIND_SHADER_RESOURCE`, `CreateVideoProcessorInputView` fails
  with `E_INVALIDARG`); without them it stays in the scene.
- **`gpui_windows::present_d3d11_surface(&texture)`** shows the texture's current contents in every
  visual that shows it, from any thread, without drawing any window. It returns `false` when some
  window draws the texture in its scene instead (or none has drawn it yet), and the app then
  notifies the views as before. Hidden and minimized windows are skipped and catch up at the next
  present.
- **The visual tree** (`surface_layers.rs`): the composition target's root has no content; its
  children are a visual per surface, in scene order, and the content visual on top. Each surface's
  visual has a composition swap chain (BGRA, `DXGI_ALPHA_MODE_IGNORE`, two buffers) the size of
  the surface on screen, into which the device's video processor scales and converts the NV12
  texture (`VideoProcessorBlt`, with the surface's BT.709/BT.601 limited/full color space, the
  visible size and the `object_fit` crop as the source rectangle, and auto processing off so the
  driver adds no "enhancements"). The video processor runs on the video context, so it never
  touches the pipeline state GPUI owns on the immediate context.
- **The hole:** the renderer draws a promoted surface with a blend state that multiplies the target
  by one minus the surface's alpha (its rounded-corner coverage times its opacity), so the visual
  shows through exactly as much as the surface would have covered, over whatever the scene drew
  beneath it. The hole has the surface's depth, so opaque quads drawn later still cover it, and
  everything drawn later composes over the transparent hole. Over the UI, the visual is clipped
  to the content mask with hard edges, and the result is the same arithmetic as drawing the
  surface in the scene.
- **A surface over another surface's visual** (a picture-in-picture over a full-screen video)
  can't rely on the content beneath it, which is the other surface's hole: its visual clips its own
  rounded corners (`IDCompositionRectangleClip` radii, soft border mode) and applies its opacity
  (an effect group). Where opaque content lies between the two (a frame around the
  picture-in-picture), the antialiased pixels of its corners blend the lower video in once more:
  `c(1 - c)` of the difference between the two videos, on a few pixels per corner (19 pixels of
  one corner, at most 70 of 255, in the proof below). Being exact there would take a per-pixel
  choice between the two clip modes.
- **Geometry follows the scene:** offsets, clips, order and swap chain sizes change only when the
  window draws, and are committed (`IDCompositionDevice::Commit`) right after the content's
  present, so a moved or resized video never shows out of place. A resized swap chain is filled
  and presented before the commit.
- **Subpixel text over a hole:** the subpixel blend state now adds the glyph's mean coverage to the
  target's alpha (`SRC1_ALPHA`, `INV_SRC1_ALPHA`) instead of leaving it; over an opaque target the
  alpha stays one, so nothing changes there, and over a hole the visual beneath is no longer added
  to the text.
- **Fallbacks:** a surface stays in the scene, drawn as before, when the window has no
  DirectComposition (`GPUI_DISABLE_DIRECT_COMPOSITION`), when the device has no video processor that
  converts NV12 to BGRA (logged once per device), when its texture belongs to another device (after
  a device loss) or lacks the binds above, and when creating its swap chain or visual fails (logged
  once per surface, which then stays in the scene). A present that fails returns `false` and moves
  the surface to the scene at the window's next draw. A lost device drops every visual with its
  swap chain.

Upstream: Zed's video on Windows is CPU-converted RGB in the scene; this is the piece that makes a
GPU video surface cheap enough for an app that shows two of them all day. The API is two calls and
a flag, and it changes nothing for surfaces that don't ask.

How it was tested (app-rust, `RESULTADOS-F312.md` of its task F3.12):
- `provas/p1-superficie --camada`: the same two windows as the scene proof, checked pixel by pixel
  (the colors of both color spaces, rounded corners, the 1088-line padding, 50% opacity, a
  picture-in-picture over a video, the same texture in a second window, a texture from another
  device); every frame shown without a window draw. With `--mexer`, the window is resized and then
  gets a `WM_DPICHANGED` to 96 DPI, and the visual follows the hole.
- `provas/f39-medidas`, two 1080p60 lives in the real app on a 2560x1600 150% panel, interleaved
  runs before and after the patch, and Chromium (the Electron app) the same night: the app went
  from 22.7% to 14.6% of a core (16.4% over 10 minutes; Chromium 20.9%), DWM from 42.7% to 17.0%
  of a core (Chromium 22.2%) and from 51% to 17% of the GPU (Chromium 17%), and the glass-to-glass
  latency dropped by 4.5 ms, with the same frame rate. The UI thread went from 6.4% of a core to
  zero: windows no longer draw for video frames.
- The app's UI scenarios against a test room (fullscreen 1:1 pixel checks of a color-bar video,
  picture-in-picture, pop-out windows, resizing) and its screenshot gallery.

## 4. Frames only for windows that ask (Windows)

The `VSyncProvider` thread waited for `DwmFlush` and invalidated every window at every vblank,
shown or not, so every shown window got a `WM_PAINT` and ran its frame callback 144 times a second
(on a 144 Hz primary monitor) with nothing to draw, and the thread itself woke as often with every
window hidden in the tray. Measured in the app-rust app sitting idle: the UI thread at 197 context
switches a second and the vsync thread at 173, more than the app's own work. GPUI already has the
hooks that demand-driven platforms use; this implements them on Windows. One commit:

- **`frame_waker` and `schedule_frame`** set a per-window "frame requested" flag and wake the vsync
  thread. GPUI calls the waker when the window becomes dirty, and both when frame demand remains
  after a frame (next-frame callbacks, `request_animation_frame`, scene animations).
- **The vsync thread** invalidates only the shown windows that asked, and clears their flag. While
  no shown window asks, it stops waiting for vblanks and sleeps until a window asks, looking at the
  windows every 250 ms for presentability changes (cloaking sends no message) and a lost device.
- **`draw_window`** clears the flag (the frame answers the request), and asks again when a draw is
  deferred because another draw is on the stack; GPUI's own deferral of a re-entrant frame request
  (`draw_in_progress`) wakes the platform too (`gpui-pre`, one line), since a demand-driven
  platform otherwise never asks again.

What changes for apps: nothing for code that notifies, requests animation frames or uses next-frame
callbacks; a window no longer gets a free frame callback at every vblank. The high-rate-input
"keep presenting" heuristic now only lasts while something requests frames, as on the other
demand-driven platforms.

How it was tested (app-rust, `RESULTADOS-F312.md` of its task F3.12): the app idle in a window,
before and after: the UI thread from 198 wakes a second (0.46% of a core) to 0.04, the vsync thread
from 173 to 4 (its 250 ms look), in a window and in the tray, and DWM from 6.8% to 3.1% of a core
(also in the tray, with no window shown: waiting on `DwmFlush` every vblank kept it busy). The
app-rust proofs P1, P2, P3 and P5 (windows, text input, the tray and its states: minimized, hidden,
behind another window), its 21 UI scenarios against a test room and its pixel screenshots, which
all depend on frames arriving when asked.

## 5. Skip windows already destroyed (Windows)

A window stays in the platform's list from its `DestroyWindow` (in the window's drop task) until
the platform handles the `WM_GPUI_CLOSE_ONE_WINDOW` that `WM_DESTROY` posts. The vsync thread
posted `WM_GPUI_PRESENTABILITY_CHANGED` and called `RedrawWindow` on it meanwhile, which logged
"invalid window handle" (0x80070578) once or twice for every window closed. The thread now skips a
window for which `IsWindow` is false. One commit.

How it was tested: app-rust's `crates/app/examples/fechar_janela.rs`, which opens and closes
windows and prints each error with its file and line: no error from `platform.rs` with the patch.
