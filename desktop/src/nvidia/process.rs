use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;

use bukospeak_core::proto::audio::FRAME_SAMPLES;
use bukospeak_maxine::{Architecture, Effect, Kind, Runtime};

// NVIDIA's effects run in a process of their own, the app started again with this argument: a
// process that loaded CUDA holds the card until it ends, so the card sleeps again only once the
// call that used it is over.
const ARGUMENT: &str = "--nvidia-effect";

const FRAME_BYTES: usize = FRAME_SAMPLES * size_of::<f32>();

const READY: u8 = 0;
const RUN: u8 = 0;
const RESET: u8 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("starting the effect's process: {0}")]
    Start(io::Error),
    #[error("the effect's process ended before its effect was ready, {0}")]
    NotReady(ExitStatus),
    #[error("the effect's process: {0}")]
    Pipe(#[from] io::Error),
    #[error("started without the effect's folder, architecture and kind")]
    Arguments,
    #[error("the app asked for {0}, which is nothing")]
    Request(u8),
    #[error(transparent)]
    Maxine(#[from] bukospeak_maxine::Error),
}

pub fn serve_effect_if_asked() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_none_or(|argument| argument != ARGUMENT) {
        return;
    }
    let code = match serve(arguments) {
        Ok(()) => 0,
        Err(error) => {
            tracing::warn!("serving NVIDIA's effect: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn serve(mut arguments: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (Some(folder), Some(architecture), Some(kind)) = (arguments.next(), arguments.next(), arguments.next()) else {
        return Err(Error::Arguments);
    };
    let parse = |text: OsString| text.into_string().map_err(|_| Error::Arguments);
    let architecture: Architecture = parse(architecture)?.parse()?;
    let kind: Kind = parse(kind)?.parse()?;
    let runtime = Arc::new(Runtime::load(&PathBuf::from(folder))?);
    let mut served = Served { effect: Effect::new(&runtime, kind, architecture)?, failing: false };
    let mut output = io::stdout().lock();
    output.write_all(&[READY])?;
    output.flush()?;
    answer(io::stdin().lock(), output, &mut served)
}

trait Serve {
    fn run(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]);

    fn reset(&mut self);
}

struct Served {
    effect: Effect,
    failing: bool,
}

impl Serve for Served {
    fn run(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) {
        match self.effect.run(frame, out) {
            Ok(()) => self.failing = false,
            Err(error) => {
                if !std::mem::replace(&mut self.failing, true) {
                    tracing::warn!("running NVIDIA's effect: {error}");
                }
                // Better the voice with its noise, and a little early, than none.
                out.copy_from_slice(frame);
            }
        }
    }

    fn reset(&mut self) {
        if let Err(error) = self.effect.reset() {
            tracing::warn!("resetting NVIDIA's effect: {error}");
        }
    }
}

fn answer(mut requests: impl Read, mut replies: impl Write, effect: &mut impl Serve) -> Result<(), Error> {
    let mut request = [0; 1];
    let mut bytes = [0; FRAME_BYTES];
    let (mut frame, mut out) = ([0.0; FRAME_SAMPLES], [0.0; FRAME_SAMPLES]);
    loop {
        match requests.read_exact(&mut request) {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            read => read?,
        }
        match request[0] {
            RUN => {
                requests.read_exact(&mut bytes)?;
                decode(&bytes, &mut frame);
                effect.run(&frame, &mut out);
                encode(&out, &mut bytes);
                replies.write_all(&bytes)?;
                replies.flush()?;
            }
            RESET => effect.reset(),
            other => return Err(Error::Request(other)),
        }
    }
}

pub struct EffectProcess {
    child: Child,
    link: Link<ChildStdin, ChildStdout>,
}

impl EffectProcess {
    pub fn start(folder: &Path, architecture: Architecture, kind: Kind) -> Result<Self, Error> {
        let mut child = Command::new(std::env::current_exe().map_err(Error::Start)?)
            .arg(ARGUMENT)
            .arg(folder)
            .arg(architecture.name())
            .arg(kind.name())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(Error::Start)?;
        let requests = child.stdin.take().expect("the child's input is piped");
        let replies = child.stdout.take().expect("the child's output is piped");
        // Built now so that its drop ends the child on an error from here on.
        let mut process = Self { child, link: Link { requests, replies } };
        let mut ready = [0; 1];
        match process.link.replies.read_exact(&mut ready) {
            Ok(()) => Ok(process),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Err(Error::NotReady(process.child.wait()?)),
            Err(error) => Err(error.into()),
        }
    }

    pub fn run(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) -> Result<(), Error> {
        Ok(self.link.run(frame, out)?)
    }

    pub fn reset(&mut self) -> Result<(), Error> {
        Ok(self.link.reset()?)
    }
}

impl Drop for EffectProcess {
    fn drop(&mut self) {
        // The child keeps nothing worth a goodbye; one already gone can't be killed, but is still waited for.
        let _ = self.child.kill();
        if let Err(error) = self.child.wait() {
            tracing::warn!("ending NVIDIA's effect's process: {error}");
        }
    }
}

struct Link<W: Write, R: Read> {
    requests: W,
    replies: R,
}

impl<W: Write, R: Read> Link<W, R> {
    fn run(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) -> io::Result<()> {
        let mut request = [0; 1 + FRAME_BYTES];
        request[0] = RUN;
        encode(frame, &mut request[1..]);
        self.requests.write_all(&request)?;
        let mut reply = [0; FRAME_BYTES];
        self.replies.read_exact(&mut reply)?;
        decode(&reply, out);
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        self.requests.write_all(&[RESET])
    }
}

fn encode(samples: &[f32; FRAME_SAMPLES], bytes: &mut [u8]) {
    for (sample, bytes) in samples.iter().zip(bytes.as_chunks_mut::<{ size_of::<f32>() }>().0) {
        *bytes = sample.to_ne_bytes();
    }
}

fn decode(bytes: &[u8], samples: &mut [f32; FRAME_SAMPLES]) {
    for (sample, bytes) in samples.iter_mut().zip(bytes.as_chunks::<{ size_of::<f32>() }>().0) {
        *sample = f32::from_ne_bytes(*bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct Doubling {
        resets: usize,
    }

    impl Serve for Doubling {
        fn run(&mut self, frame: &[f32; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) {
            *out = frame.map(|sample| sample * 2.0);
        }

        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    #[test]
    fn the_app_s_frames_come_back_processed_in_order_and_resets_reach_the_effect() {
        let (served, requests) = io::pipe().unwrap();
        let (replies, answered) = io::pipe().unwrap();
        let server = thread::spawn(move || {
            let mut doubling = Doubling::default();
            answer(served, answered, &mut doubling).map(|()| doubling.resets)
        });
        let mut link = Link { requests, replies };
        let mut out = [0.0; FRAME_SAMPLES];
        for step in 0..3 {
            let frame = std::array::from_fn(|at| (step * FRAME_SAMPLES + at) as f32);
            link.run(&frame, &mut out).unwrap();
            assert_eq!(out, frame.map(|sample| sample * 2.0));
        }
        link.reset().unwrap();
        drop(link);
        assert_eq!(server.join().unwrap().unwrap(), 1);
    }

    #[test]
    fn a_request_that_is_nothing_ends_the_serving() {
        let served = answer(&[7][..], io::sink(), &mut Doubling::default());
        assert!(matches!(served, Err(Error::Request(7))));
    }
}
