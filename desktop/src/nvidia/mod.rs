mod process;

use std::path::PathBuf;
use std::sync::Arc;

use bukospeak_core::proto::audio::FRAME_SAMPLES;
use bukospeak_core::{MakeSuppressor, Suppression, Suppressor};
use bukospeak_maxine::Platform;
pub use bukospeak_maxine::{Architecture, Kind};

use self::process::EffectProcess;
pub use self::process::serve_effect_if_asked;

use bukospeak_core::install::{self, Progress};

pub fn card() -> Option<Architecture> {
    bukospeak_maxine::detect().unwrap_or_else(|error| {
        tracing::warn!("finding an RTX card: {error}");
        None
    })
}

fn folder(architecture: Architecture) -> Option<PathBuf> {
    dirs::data_local_dir().map(|folder| folder.join("bukospeak").join("nvidia").join(architecture.name()))
}

pub struct Effects {
    folder: PathBuf,
    architecture: Architecture,
    failed: Box<dyn Fn() + Send + Sync>,
}

impl Effects {
    pub fn installed(architecture: Architecture, failed: impl Fn() + Send + Sync + 'static) -> Option<Arc<Self>> {
        let folder = folder(architecture)?;
        install::is_installed(&folder).then(|| Arc::new(Self { folder, architecture, failed: Box::new(failed) }))
    }

    pub fn suppression(self: &Arc<Self>, kind: Kind) -> Suppression {
        Suppression::Plugged(Arc::new(Maker { effects: Arc::clone(self), kind }))
    }
}

struct Maker {
    effects: Arc<Effects>,
    kind: Kind,
}

impl MakeSuppressor for Maker {
    fn make(&self) -> Option<Box<dyn Suppressor>> {
        match EffectProcess::start(&self.effects.folder, self.effects.architecture, self.kind) {
            Ok(process) => Some(Box::new(Nvidia { process: Some(process), effects: Arc::clone(&self.effects), delay: self.kind.delay() })),
            Err(error) => {
                tracing::warn!("making NVIDIA's {}: {error}", self.kind.name());
                (self.effects.failed)();
                None
            }
        }
    }
}

struct Nvidia {
    // Gone once it failed, which ends its process.
    process: Option<EffectProcess>,
    effects: Arc<Effects>,
    delay: usize,
}

impl Nvidia {
    fn lose(&mut self, error: &process::Error) {
        tracing::warn!("NVIDIA's effect: {error}");
        (self.effects.failed)();
        self.process = None;
    }
}

impl Suppressor for Nvidia {
    fn delay(&self) -> usize {
        self.delay
    }

    fn process(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) {
        let ran = self.process.as_mut().map(|process| process.run(frame, out));
        match ran {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                self.lose(&error);
                out.copy_from_slice(frame);
            }
            // Better the voice with its noise, and a little early, than none.
            None => out.copy_from_slice(frame),
        }
    }

    fn reset(&mut self) {
        if let Some(Err(error)) = self.process.as_mut().map(EffectProcess::reset) {
            self.lose(&error);
        }
    }
}

pub fn install(server: &str, architecture: Architecture, progress: impl FnMut(Progress)) -> Result<(), install::Error> {
    let folder = folder(architecture).ok_or(install::Error::NoFolder)?;
    if install::is_installed(&folder) {
        return Ok(());
    }
    let platform = Platform::current().expect("an RTX card is detected only on a supported platform");
    install::install(server, &platform.download(architecture), &folder, progress)
}
