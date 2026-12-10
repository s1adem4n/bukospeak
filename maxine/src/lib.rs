mod detect;
mod runtime;

use std::str::FromStr;

pub use detect::detect;
pub use runtime::{Effect, Runtime, Severity, Status};

pub const SAMPLE_RATE: u32 = 48_000;

pub const FRAME: usize = 480;

// Each file after those it uses; the SDK's NVRTC is left out, as nothing loads it.
pub const WINDOWS_RUNTIME: [&str; 6] = [
    "bin/external/cuda/bin/cublasLt64_12.dll",
    "bin/external/cuda/bin/cublas64_12.dll",
    "bin/external/cuda/bin/cufft64_11.dll",
    "bin/external/nvtrt/bin/nvinfer_10.dll",
    "bin/external/openssl/bin/libcrypto-3-x64.dll",
    "bin/NVAudioEffects.dll",
];

// The SDK's cuDNN libraries are left out, as neither the runtime nor the effects load them.
pub const LINUX_RUNTIME: [&str; 8] = [
    "external/cuda/lib/libcudart.so.12",
    "external/cuda/lib/libcublasLt.so.12",
    "external/cuda/lib/libcublas.so.12",
    "external/cuda/lib/libcufft.so.11",
    "external/cuda/lib/libnvrtc.so.12",
    "external/cuda/lib/libnvinfer.so.10",
    "external/cuda/lib/libnvinfer_plugin.so.10",
    "nvafx/lib/libnv_audiofx.so",
];

pub const LICENSES: &str = "license";

const DOWNLOAD_PREFIX: &str = "maxine-";
const LINUX_PREFIX: &str = "linux-";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    Windows,
    Linux,
}

impl Platform {
    pub const ALL: [Self; 2] = [Self::Windows, Self::Linux];

    pub const fn current() -> Option<Self> {
        #[cfg(windows)]
        {
            Some(Self::Windows)
        }
        #[cfg(target_os = "linux")]
        {
            Some(Self::Linux)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            None
        }
    }

    pub fn download(self, architecture: Architecture) -> String {
        match self {
            // Kept without a platform segment so earlier Windows clients find their download.
            Self::Windows => format!("{DOWNLOAD_PREFIX}{}", architecture.name()),
            Self::Linux => format!("{DOWNLOAD_PREFIX}{LINUX_PREFIX}{}", architecture.name()),
        }
    }

    pub fn of_download(name: &str) -> Option<(Self, Architecture)> {
        let rest = name.strip_prefix(DOWNLOAD_PREFIX)?;
        match rest.strip_prefix(LINUX_PREFIX) {
            Some(architecture) => Some((Self::Linux, architecture.parse().ok()?)),
            None => Some((Self::Windows, rest.parse().ok()?)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Architecture {
    Turing,
    Ampere,
    Ada,
    Blackwell,
}

impl Architecture {
    pub const ALL: [Self; 4] = [Self::Turing, Self::Ampere, Self::Ada, Self::Blackwell];

    pub fn name(self) -> &'static str {
        match self {
            Self::Turing => "turing",
            Self::Ampere => "ampere",
            Self::Ada => "ada",
            Self::Blackwell => "blackwell",
        }
    }

    pub fn sm(self) -> &'static str {
        match self {
            Self::Turing => "75",
            Self::Ampere => "86",
            Self::Ada => "89",
            Self::Blackwell => "120",
        }
    }

    // GeForce and workstation cards with Tensor Cores only: not Pascal, Jetson's Ampere or Hopper.
    pub fn of_compute_capability(major: i32, minor: i32) -> Option<Self> {
        match (major, minor) {
            (7, 5) => Some(Self::Turing),
            (8, 0 | 6) => Some(Self::Ampere),
            (8, 9) => Some(Self::Ada),
            (10 | 12, _) => Some(Self::Blackwell),
            _ => None,
        }
    }
}

impl FromStr for Architecture {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        Self::ALL.into_iter().find(|architecture| architecture.name() == name).ok_or_else(|| Error::Architecture(name.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    DereverbDenoiser,
    StudioVoiceLowLatency,
}

impl Kind {
    pub const ALL: [Self; 2] = [Self::DereverbDenoiser, Self::StudioVoiceLowLatency];

    // NVIDIA's selector for the effect.
    pub fn name(self) -> &'static str {
        match self {
            Self::DereverbDenoiser => "dereverb_denoiser",
            Self::StudioVoiceLowLatency => "studio_voice_low_latency",
        }
    }

    pub fn feature(self) -> &'static str {
        match self {
            Self::DereverbDenoiser => "nvafxdereverbdenoiser",
            Self::StudioVoiceLowLatency => "nvafxstudiovoicelowlatency",
        }
    }

    pub fn linux_package(self) -> &'static str {
        match self {
            Self::DereverbDenoiser => "dereverb_denoiser",
            Self::StudioVoiceLowLatency => "studio_voice",
        }
    }

    // In frames, measured on an RTX 3060: the runtime takes one frame at a time but runs the
    // model on eight.
    pub fn delay(self) -> usize {
        match self {
            Self::DereverbDenoiser => 8,
            Self::StudioVoiceLowLatency => 7,
        }
    }

    pub fn model(self) -> &'static str {
        match self {
            Self::DereverbDenoiser => "dereverb_denoiser_48k.trtpkg",
            Self::StudioVoiceLowLatency => "studio_voice_low_latency_48k.trtpkg",
        }
    }
}

impl FromStr for Kind {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        Self::ALL.into_iter().find(|kind| kind.name() == name).ok_or_else(|| Error::Kind(name.to_owned()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("NVIDIA's runtime runs only on Windows and Linux")]
    Unsupported,
    #[error("no architecture is called {0}")]
    Architecture(String),
    #[error("no effect is called {0}")]
    Kind(String),
    #[error("loading {path}: {source}")]
    Library { path: std::path::PathBuf, source: libloading::Error },
    #[error("NVIDIA's runtime has no {name:?}: {source}")]
    Symbol { name: &'static std::ffi::CStr, source: libloading::Error },
    #[error("{call}: {status}")]
    Call { call: &'static str, status: Status },
    #[error("CUDA's {call}: error {code}")]
    Cuda { call: &'static str, code: i32 },
    #[error("NVML's {call}: error {code}")]
    Nvml { call: &'static str, code: i32 },
    #[error("the effect takes frames of {supported:?} samples, not {FRAME}")]
    Frame { supported: Vec<u32> },
    #[error("{0} can't be passed to the runtime: it isn't UTF-8 or holds a nul")]
    Path(std::path::PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn architectures_and_effects_go_by_their_names() {
        for architecture in Architecture::ALL {
            assert_eq!(architecture.name().parse::<Architecture>().unwrap(), architecture);
        }
        for kind in Kind::ALL {
            assert_eq!(kind.name().parse::<Kind>().unwrap(), kind);
        }
        assert!("kepler".parse::<Architecture>().is_err());
    }

    #[test]
    fn each_platform_and_architecture_has_a_download_of_its_own() {
        for platform in Platform::ALL {
            for architecture in Architecture::ALL {
                assert_eq!(Platform::of_download(&platform.download(architecture)), Some((platform, architecture)));
            }
        }
        assert_eq!(Platform::of_download("ampere"), None);
        assert_eq!(Platform::of_download("maxine-../ampere"), None);
        assert_eq!(Platform::of_download("maxine-linux-../ampere"), None);
        assert_eq!(Platform::of_download("maxine-macos-ampere"), None);
    }

    #[test]
    fn rtx_cards_have_architectures_and_others_none() {
        assert_eq!(Architecture::of_compute_capability(7, 5), Some(Architecture::Turing));
        assert_eq!(Architecture::of_compute_capability(8, 6), Some(Architecture::Ampere));
        assert_eq!(Architecture::of_compute_capability(8, 9), Some(Architecture::Ada));
        assert_eq!(Architecture::of_compute_capability(12, 0), Some(Architecture::Blackwell));
        for (major, minor) in [(6, 1), (8, 7), (9, 0)] {
            assert_eq!(Architecture::of_compute_capability(major, minor), None);
        }
    }

    #[test]
    fn the_runtime_comes_last_after_what_it_uses() {
        assert_eq!(WINDOWS_RUNTIME.last(), Some(&"bin/NVAudioEffects.dll"));
        assert_eq!(LINUX_RUNTIME.last(), Some(&"nvafx/lib/libnv_audiofx.so"));
    }
}
