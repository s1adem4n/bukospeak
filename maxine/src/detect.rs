use crate::{Architecture, Error};

#[cfg(windows)]
pub fn detect() -> Result<Option<Architecture>, Error> {
    use std::ffi::{CStr, c_char};

    const CUDA_ERROR_NO_DEVICE: i32 = 100;
    const COMPUTE_CAPABILITY_MAJOR: i32 = 75;
    const COMPUTE_CAPABILITY_MINOR: i32 = 76;

    let Some(cuda) = load_cuda() else {
        // NVIDIA's driver isn't installed.
        return Ok(None);
    };
    let check = |call: &'static str, code: i32| if code == 0 { Ok(()) } else { Err(Error::Cuda { call, code }) };
    // SAFETY: each type is as `cuda.h` declares it, and the library stays loaded past the last call.
    let (init, device_get, attribute, name) = unsafe {
        (
            *cuda.get::<unsafe extern "C" fn(u32) -> i32>(c"cuInit").map_err(|source| Error::Symbol { name: c"cuInit", source })?,
            *cuda
                .get::<unsafe extern "C" fn(*mut i32, i32) -> i32>(c"cuDeviceGet")
                .map_err(|source| Error::Symbol { name: c"cuDeviceGet", source })?,
            *cuda
                .get::<unsafe extern "C" fn(*mut i32, i32, i32) -> i32>(c"cuDeviceGetAttribute")
                .map_err(|source| Error::Symbol { name: c"cuDeviceGetAttribute", source })?,
            *cuda
                .get::<unsafe extern "C" fn(*mut c_char, i32, i32) -> i32>(c"cuDeviceGetName")
                .map_err(|source| Error::Symbol { name: c"cuDeviceGetName", source })?,
        )
    };
    // SAFETY: no flags, as CUDA asks.
    match unsafe { init(0) } {
        CUDA_ERROR_NO_DEVICE => return Ok(None),
        code => check("cuInit", code)?,
    }
    let mut device = 0;
    // SAFETY: CUDA writes the first device where the pointer points.
    check("cuDeviceGet", unsafe { device_get(&mut device, 0) })?;
    let (mut major, mut minor) = (0, 0);
    // SAFETY: CUDA writes each attribute of the device where its pointer points.
    check("cuDeviceGetAttribute", unsafe { attribute(&mut major, COMPUTE_CAPABILITY_MAJOR, device) })?;
    // SAFETY: as above.
    check("cuDeviceGetAttribute", unsafe { attribute(&mut minor, COMPUTE_CAPABILITY_MINOR, device) })?;
    let mut buffer = [0 as c_char; 256];
    // SAFETY: CUDA writes the device's name, nul-terminated, into no more than the buffer's length.
    check("cuDeviceGetName", unsafe { name(buffer.as_mut_ptr(), buffer.len() as i32, device) })?;
    // SAFETY: CUDA terminated the name within the buffer.
    Ok(effects_run_on(major, minor, unsafe { CStr::from_ptr(buffer.as_ptr()) }))
}

#[cfg(windows)]
fn load_cuda() -> Option<libloading::Library> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};

    // SAFETY: the driver's CUDA library does nothing unsound on loading; it is loaded only from
    // the system folder, where the driver puts it.
    unsafe { Library::load_with_flags("nvcuda.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok().map(libloading::Library::from)
}

#[cfg(target_os = "linux")]
pub fn detect() -> Result<Option<Architecture>, Error> {
    // NVML rather than CUDA: a process that initialized CUDA holds the card until it ends, which
    // keeps a laptop's card from ever sleeping while the app runs; NVML lets it go on shutdown.
    use std::ffi::{CStr, c_char, c_void};

    const NVML_ERROR_DRIVER_NOT_LOADED: i32 = 9;
    const NVML_DEVICE_NAME_V2_BUFFER_SIZE: usize = 96;

    type Device = *mut c_void;

    // SAFETY: the driver's NVML library does nothing unsound on loading; the dynamic linker
    // resolves the SONAME from the system's configured library paths.
    let Ok(nvml) = (unsafe { libloading::Library::new("libnvidia-ml.so.1") }) else {
        // NVIDIA's driver isn't installed.
        return Ok(None);
    };
    let check = |call: &'static str, code: i32| if code == 0 { Ok(()) } else { Err(Error::Nvml { call, code }) };
    // SAFETY: each type is as `nvml.h` declares it, and the library stays loaded past the last call.
    let (init, shutdown, count, handle, capability, name) = unsafe {
        (
            *nvml.get::<unsafe extern "C" fn() -> i32>(c"nvmlInit_v2").map_err(|source| Error::Symbol { name: c"nvmlInit_v2", source })?,
            *nvml
                .get::<unsafe extern "C" fn() -> i32>(c"nvmlShutdown")
                .map_err(|source| Error::Symbol { name: c"nvmlShutdown", source })?,
            *nvml
                .get::<unsafe extern "C" fn(*mut u32) -> i32>(c"nvmlDeviceGetCount_v2")
                .map_err(|source| Error::Symbol { name: c"nvmlDeviceGetCount_v2", source })?,
            *nvml
                .get::<unsafe extern "C" fn(u32, *mut Device) -> i32>(c"nvmlDeviceGetHandleByIndex_v2")
                .map_err(|source| Error::Symbol { name: c"nvmlDeviceGetHandleByIndex_v2", source })?,
            *nvml
                .get::<unsafe extern "C" fn(Device, *mut i32, *mut i32) -> i32>(c"nvmlDeviceGetCudaComputeCapability")
                .map_err(|source| Error::Symbol { name: c"nvmlDeviceGetCudaComputeCapability", source })?,
            *nvml
                .get::<unsafe extern "C" fn(Device, *mut c_char, u32) -> i32>(c"nvmlDeviceGetName")
                .map_err(|source| Error::Symbol { name: c"nvmlDeviceGetName", source })?,
        )
    };
    // SAFETY: NVML takes no arguments to start.
    match unsafe { init() } {
        NVML_ERROR_DRIVER_NOT_LOADED => return Ok(None),
        code => check("nvmlInit_v2", code)?,
    }
    let found = (|| {
        let mut devices = 0;
        // SAFETY: NVML writes the number of devices where the pointer points.
        check("nvmlDeviceGetCount_v2", unsafe { count(&mut devices) })?;
        if devices == 0 {
            return Ok(None);
        }
        let mut device: Device = std::ptr::null_mut();
        // SAFETY: NVML writes the first device's handle where the pointer points.
        check("nvmlDeviceGetHandleByIndex_v2", unsafe { handle(0, &mut device) })?;
        let (mut major, mut minor) = (0, 0);
        // SAFETY: the handle is NVML's, and it writes each number where its pointer points.
        check("nvmlDeviceGetCudaComputeCapability", unsafe { capability(device, &mut major, &mut minor) })?;
        let mut buffer = [0 as c_char; NVML_DEVICE_NAME_V2_BUFFER_SIZE];
        // SAFETY: NVML writes the device's name, nul-terminated, into no more than the buffer's length.
        check("nvmlDeviceGetName", unsafe { name(device, buffer.as_mut_ptr(), buffer.len() as u32) })?;
        // SAFETY: NVML terminated the name within the buffer.
        Ok(effects_run_on(major, minor, unsafe { CStr::from_ptr(buffer.as_ptr()) }))
    })();
    // SAFETY: NVML was initialized above and nothing uses it after. A failed shutdown leaves
    // nothing to undo: the card is told either way.
    let _ = unsafe { shutdown() };
    found
}

#[cfg(any(windows, target_os = "linux"))]
fn effects_run_on(major: i32, minor: i32, name: &std::ffi::CStr) -> Option<Architecture> {
    // GeForce GTX 16 cards are Turing too, but lack the Tensor Cores the effects need.
    Architecture::of_compute_capability(major, minor).filter(|_| name.to_string_lossy().contains("RTX"))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn detect() -> Result<Option<Architecture>, Error> {
    Ok(None)
}
