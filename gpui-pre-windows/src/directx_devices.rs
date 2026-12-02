use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use gpui_util::ResultExt;
use itertools::Itertools;
use parking_lot::Mutex;
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG,
            D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS, D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS,
            D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
            ID3D11Multithread,
        },
        Dxgi::{
            CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS,
            IDXGIAdapter1, IDXGIFactory6,
        },
    },
};
use windows::core::Interface;

/// The device GPUI renders with, and how many times it has changed; see [`current_d3d11_device`].
static CURRENT_DEVICE: Mutex<(Option<ID3D11Device>, u64)> = Mutex::new((None, 0));
/// The generation in [`CURRENT_DEVICE`], readable without taking its lock.
static DEVICE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns the Direct3D 11 device that GPUI renders with, and its generation. Returns `None`
/// while GPUI has no device: before the app finishes launching, or while it runs headless.
///
/// Textures that [`gpui::surface`] shows, such as frames from a hardware video decoder, must be
/// created on this device. The device has video support when the driver allows it, and its
/// immediate context has multithread protection on, so other threads may use it too, for example
/// to decode or copy video frames. They must not change its pipeline state (shaders, resource
/// views, render targets, viewports and the rasterizer, blend and depth state), which GPUI owns.
///
/// GPUI replaces the device when it's lost, for example by a driver update or reset, and the
/// generation then increases. Surfaces whose texture belongs to an earlier device aren't drawn, so
/// recreate the textures on the new device. [`d3d11_device_generation`] tells cheaply whether
/// that happened.
pub fn current_d3d11_device() -> Option<(ID3D11Device, u64)> {
    let current = CURRENT_DEVICE.lock();
    current.0.clone().map(|device| (device, current.1))
}

/// Returns the generation of the device [`current_d3d11_device`] returns. It increases every
/// time GPUI's device changes, including when GPUI drops its device to run headless.
pub fn d3d11_device_generation() -> u64 {
    DEVICE_GENERATION.load(Ordering::Acquire)
}

/// Publishes the device GPUI's windows render with from now on, or that there's none.
pub(crate) fn set_current_device(device: Option<&ID3D11Device>) {
    let mut current = CURRENT_DEVICE.lock();
    current.0 = device.cloned();
    current.1 += 1;
    DEVICE_GENERATION.store(current.1, Ordering::Release);
}

pub(crate) fn try_to_recover_from_device_lost<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    (0..5)
        .map(|i| {
            if i > 0 {
                // Add a small delay before retrying
                std::thread::sleep(std::time::Duration::from_millis(100 + i * 10));
            }
            f()
        })
        .find_or_last(Result::is_ok)
        .unwrap()
        .context("DirectXRenderer failed to recover from lost device after multiple attempts")
}

#[derive(Clone)]
pub(crate) struct DirectXDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
}

impl DirectXDevices {
    pub(crate) fn new() -> Result<Self> {
        let debug_layer_available = check_debug_layer_available();
        let dxgi_factory =
            get_dxgi_factory(debug_layer_available).context("Creating DXGI factory")?;
        let (adapter, device, device_context, feature_level) =
            get_adapter(&dxgi_factory, debug_layer_available).context("Getting DXGI adapter")?;
        match feature_level {
            D3D_FEATURE_LEVEL_11_1 => {
                log::info!("Created device with Direct3D 11.1 feature level.")
            }
            D3D_FEATURE_LEVEL_11_0 => {
                log::info!("Created device with Direct3D 11.0 feature level.")
            }
            D3D_FEATURE_LEVEL_10_1 => {
                log::info!("Created device with Direct3D 10.1 feature level.")
            }
            _ => unreachable!(),
        }
        enable_multithread_protection(&device_context);

        Ok(Self {
            adapter,
            dxgi_factory,
            device,
            device_context,
        })
    }
}

#[inline]
fn check_debug_layer_available() -> bool {
    #[cfg(debug_assertions)]
    {
        use windows::Win32::Graphics::Dxgi::{DXGIGetDebugInterface1, IDXGIInfoQueue};

        unsafe { DXGIGetDebugInterface1::<IDXGIInfoQueue>(0) }
            .log_err()
            .is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

#[inline]
fn get_dxgi_factory(debug_layer_available: bool) -> Result<IDXGIFactory6> {
    let factory_flag = if debug_layer_available {
        DXGI_CREATE_FACTORY_DEBUG
    } else {
        #[cfg(debug_assertions)]
        log::warn!(
            "Failed to get DXGI debug interface. DirectX debugging features will be disabled."
        );
        DXGI_CREATE_FACTORY_FLAGS::default()
    };
    unsafe { Ok(CreateDXGIFactory2(factory_flag)?) }
}

#[inline]
fn get_adapter(
    dxgi_factory: &IDXGIFactory6,
    debug_layer_available: bool,
) -> Result<(
    IDXGIAdapter1,
    ID3D11Device,
    ID3D11DeviceContext,
    D3D_FEATURE_LEVEL,
)> {
    for adapter_index in 0.. {
        let adapter: IDXGIAdapter1 = unsafe { dxgi_factory.EnumAdapters(adapter_index)?.cast()? };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let gpu_name = String::from_utf16_lossy(&desc.Description)
                .trim_matches(char::from(0))
                .to_string();
            log::info!("Using GPU: {}", gpu_name);
        }
        // Check to see whether the adapter supports Direct3D 11 and create
        // the device if it does.
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        if let Some(device) = get_device(
            &adapter,
            Some(&mut context),
            Some(&mut feature_level),
            debug_layer_available,
        )
        .log_err()
        {
            return Ok((adapter, device, context.unwrap(), feature_level));
        }
    }

    unreachable!()
}

#[inline]
fn get_device(
    adapter: &IDXGIAdapter1,
    context: Option<*mut Option<ID3D11DeviceContext>>,
    feature_level: Option<*mut D3D_FEATURE_LEVEL>,
    debug_layer_available: bool,
) -> Result<ID3D11Device> {
    let device_flags = if debug_layer_available {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT
    };
    // Video support lets a hardware video decoder share this device, so that surfaces can show its
    // frames without copying them between devices. Some drivers refuse it.
    let device = create_device(
        adapter,
        device_flags | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        context,
        feature_level,
    )
    .or_else(|error| {
        log::info!("Creating the Direct3D device without video support: {error:#}");
        create_device(adapter, device_flags, context, feature_level)
    })?;
    let mut data = D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS::default();
    unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS,
                &mut data as *mut _ as _,
                std::mem::size_of::<D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS>() as u32,
            )
            .context("Checking GPU device feature support")?;
    }
    if data
        .ComputeShaders_Plus_RawAndStructuredBuffers_Via_Shader_4_x
        .as_bool()
    {
        Ok(device)
    } else {
        Err(anyhow::anyhow!(
            "Required feature StructuredBuffer is not supported by GPU/driver"
        ))
    }
}

#[inline]
fn create_device(
    adapter: &IDXGIAdapter1,
    device_flags: D3D11_CREATE_DEVICE_FLAG,
    context: Option<*mut Option<ID3D11DeviceContext>>,
    feature_level: Option<*mut D3D_FEATURE_LEVEL>,
) -> Result<ID3D11Device> {
    let mut device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            device_flags,
            // 4x MSAA is required for Direct3D Feature Level 10.1 or better
            Some(&[
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            feature_level,
            context,
        )?;
    }
    device.context("Direct3D created no device")
}

/// Lets threads other than GPUI's use the immediate context, as a hardware video decoder sharing
/// the device does. Each call on the immediate context then takes a lock.
fn enable_multithread_protection(device_context: &ID3D11DeviceContext) {
    match device_context.cast::<ID3D11Multithread>() {
        // Returns whether the protection was on before.
        Ok(multithread) => _ = unsafe { multithread.SetMultithreadProtected(true) },
        Err(error) => log::warn!("Direct3D multithread protection is unavailable: {error}"),
    }
}
