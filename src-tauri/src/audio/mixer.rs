use std::collections::VecDeque;
type Frame = [f32; 2];
#[derive(Default)]
struct Samples {
    frames: VecDeque<Frame>,
    phase: f64,
}
impl Samples {
    fn next(&mut self, step: f64) -> Frame {
        let index = self.phase as usize;
        if self.frames.len() <= index + 1 {
            return [0.; 2];
        }
        let fraction = self.phase.fract() as f32;
        let frame = std::array::from_fn(|channel| {
            self.frames[index][channel] * (1. - fraction)
                + self.frames[index + 1][channel] * fraction
        });
        self.phase += step;
        let count = (self.phase as usize).min(self.frames.len());
        self.frames.drain(..count);
        self.phase -= count as f64;
        frame
    }
}
fn mix(mic: f32, app: f32, gain: f32) -> f32 {
    ((mic + app) * gain).tanh()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linear() {
        let mut input = Samples::default();
        input.frames.extend([[0., 1.], [1., 0.], [0., 1.]]);
        assert_eq!(input.next(0.5), [0., 1.]);
        assert_eq!(input.next(0.5), [0.5, 0.5]);
        assert_eq!(input.next(0.5), [1., 0.]);
    }
    #[test]
    fn limiter() {
        assert_eq!(mix(1., -1., 1.), 0.);
        assert!(mix(1., 1., 1.) < 1.);
        assert_eq!(mix(-2., 0., 1.), -mix(2., 0., 1.));
    }
}
#[cfg(windows)]
pub use native::*;
#[cfg(windows)]
mod native {
    use super::*;
    use crate::audio::{wasapi, AudioMixConfig, AudioMixStatus, ENGINE};
    use parking_lot::Mutex;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };
    use tauri::{AppHandle, Emitter};
    use windows::{
        core::{implement, Error, Interface, Ref, Result as WinResult, HRESULT},
        Win32::{
            Foundation::E_FAIL,
            Media::Audio::*,
            System::{
                Com::{StructuredStorage::*, BLOB, CLSCTX_ALL},
                Variant::VT_BLOB,
            },
        },
    };
    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Completion(mpsc::Sender<()>);
    impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
        fn ActivateCompleted(
            &self,
            _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> WinResult<()> {
            let _ = self.0.send(());
            Ok(())
        }
    }
    fn loopback(pid: u32) -> WinResult<IAudioClient> {
        unsafe {
            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            // 使用 ManuallyDrop 防止 PROPVARIANT Drop 时对指向栈上 params 的 VT_BLOB 误调 CoTaskMemFree
            let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
            let inner = &mut *prop.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of_val(&params) as u32,
                pBlobData: std::ptr::addr_of_mut!(params).cast(),
            };
            let (send, recv) = mpsc::channel();
            let callback: IActivateAudioInterfaceCompletionHandler = Completion(send).into();
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop),
                &callback,
            )?;
            recv.recv_timeout(Duration::from_secs(5))
                .map_err(|_| Error::new(E_FAIL, "进程音频激活超时"))?;
            let mut result = HRESULT::default();
            let mut object = None;
            operation.GetActivateResult(&mut result, &mut object)?;
            result.ok()?;
            object
                .ok_or_else(|| Error::new(E_FAIL, "进程音频不可用"))?
                .cast()
        }
    }
    fn client(id: &str) -> WinResult<IAudioClient> {
        unsafe { wasapi::device(id)?.Activate(CLSCTX_ALL, None) }
    }
    fn default_mic_client() -> WinResult<IAudioClient> {
        unsafe { wasapi::default_capture_device()?.Activate(CLSCTX_ALL, None) }
    }
    struct Stream(IAudioClient);
    impl Drop for Stream {
        fn drop(&mut self) {
            unsafe {
                let _ = self.0.Stop();
            }
        }
    }
    impl Stream {
        fn open(client: IAudioClient, rate: u32, process: bool) -> WinResult<Self> {
            unsafe {
                let bytes = if process { 4 } else { 8 };
                let wave = WAVEFORMATEX {
                    wFormatTag: if process { 1 } else { 3 },
                    nChannels: 2,
                    nSamplesPerSec: rate,
                    nAvgBytesPerSec: rate * bytes,
                    nBlockAlign: bytes as u16,
                    wBitsPerSample: (bytes * 4) as u16,
                    cbSize: 0,
                };
                let flags = if process {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                };
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &wave, None)?;
                Ok(Self(client))
            }
        }
    }
    struct Input {
        _stream: Stream,
        capture: IAudioCaptureClient,
        process: bool,
        samples: Samples,
        step: f64,
    }
    impl Input {
        fn open(client: IAudioClient, process: bool, target: u32) -> WinResult<Self> {
            unsafe {
                let rate = if process {
                    44100
                } else {
                    wasapi::format(&client)?.nSamplesPerSec
                };
                let stream = Stream::open(client, rate, process)?;
                let capture = stream.0.GetService()?;
                stream.0.Start()?;
                Ok(Self {
                    _stream: stream,
                    capture,
                    process,
                    samples: Samples::default(),
                    step: rate as f64 / target as f64,
                })
            }
        }
        fn read(&mut self) -> WinResult<()> {
            unsafe {
                while self.capture.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut count = 0;
                    let mut flags = 0;
                    self.capture
                        .GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    for index in 0..count as usize {
                        let frame = if silent {
                            [0.; 2]
                        } else if self.process {
                            data.cast::<[i16; 2]>()
                                .add(index)
                                .read_unaligned()
                                .map(|sample| sample as f32 / 32768.)
                        } else {
                            data.cast::<Frame>().add(index).read_unaligned()
                        };
                        self.samples.frames.push_back(frame);
                    }
                    self.capture.ReleaseBuffer(count)?;
                }
                let excess = self.samples.frames.len().saturating_sub(8192);
                self.samples.frames.drain(..excess);
                Ok(())
            }
        }
        fn next(&mut self) -> Frame {
            self.samples.next(self.step)
        }
    }
    struct Output {
        stream: Stream,
        render: IAudioRenderClient,
        capacity: u32,
        queued: VecDeque<Frame>,
    }
    impl Output {
        fn open(client: IAudioClient, rate: u32) -> WinResult<Self> {
            unsafe {
                let stream = Stream::open(client, rate, false)?;
                let render = stream.0.GetService()?;
                let capacity = stream.0.GetBufferSize()?;
                stream.0.Start()?;
                Ok(Self {
                    stream,
                    render,
                    capacity,
                    queued: VecDeque::new(),
                })
            }
        }
        fn room(&self) -> WinResult<u32> {
            unsafe {
                Ok(self
                    .capacity
                    .saturating_sub(self.stream.0.GetCurrentPadding()?))
            }
        }
        fn write(&mut self) -> WinResult<()> {
            unsafe {
                let excess = self.queued.len().saturating_sub(self.capacity as usize * 2);
                self.queued.drain(..excess);
                let count = self.room()?.min(self.queued.len() as u32);
                if count == 0 {
                    return Ok(());
                }
                let buffer = self.render.GetBuffer(count)?.cast::<Frame>();
                for (index, frame) in self.queued.drain(..count as usize).enumerate() {
                    buffer.add(index).write_unaligned(frame);
                }
                self.render.ReleaseBuffer(count, 0)
            }
        }
    }
    struct Graph {
        mic: Option<Input>,
        apps: Vec<Input>,
        output: Output,
        monitor: Option<Output>,
        rate: u32,
        fade: f32,
    }
    impl Graph {
        fn open(config: &AudioMixConfig) -> WinResult<Self> {
            let main = client(&config.output_device_id)?;
            let rate = wasapi::format(&main)?.nSamplesPerSec;
            let apps = config
                .app_pids
                .iter()
                .map(|pid| Input::open(loopback(*pid)?, true, rate))
                .collect::<WinResult<_>>()?;
            let mic_client = match config.mic_device_id.as_deref() {
                Some(id) if !id.trim().is_empty() => Some(client(id)?),
                _ => default_mic_client().ok(),
            };
            let mic = mic_client
                .map(|c| Input::open(c, false, rate))
                .transpose()?;
            let monitor = config
                .monitor_device_id
                .as_deref()
                .map(|id| Output::open(client(id)?, rate))
                .transpose()?;
            Ok(Self {
                mic,
                apps,
                output: Output::open(main, rate)?,
                monitor,
                rate,
                fade: 0.,
            })
        }
        fn tick(&mut self, config: &AudioMixConfig, peaks: &mut [f32; 3]) -> WinResult<()> {
            if let Some(input) = &mut self.mic {
                input.read()?;
            }
            for input in &mut self.apps {
                input.read()?;
            }
            for _ in 0..self.output.room()? {
                let mic = self.mic.as_mut().map(Input::next).unwrap_or_default();
                let mut apps = [0.; 2];
                for input in &mut self.apps {
                    let frame = input.next();
                    apps[0] += frame[0];
                    apps[1] += frame[1];
                }
                self.fade = (self.fade + 100. / self.rate as f32).min(1.);
                let mut output = [0.; 2];
                let mut monitor = [0.; 2];
                for channel in 0..2 {
                    let voice = if config.mic_muted {
                        0.
                    } else {
                        mic[channel] * config.mic_volume
                    };
                    let music = if config.app_muted {
                        0.
                    } else {
                        apps[channel] * config.app_volume
                    };
                    output[channel] = mix(voice, music, self.fade);
                    monitor[channel] = mix(
                        if config.monitor_app_only { 0. } else { voice },
                        music,
                        config.monitor_volume * self.fade,
                    );
                    peaks[0] = peaks[0].max(voice.abs());
                    peaks[1] = peaks[1].max(music.abs());
                    peaks[2] = peaks[2].max(output[channel].abs());
                }
                self.output.queued.push_back(output);
                if let Some(sink) = &mut self.monitor {
                    sink.queued.push_back(monitor);
                }
            }
            self.output.write()?;
            if let Some(sink) = &mut self.monitor {
                sink.write()?;
            }
            Ok(())
        }
    }
    #[derive(serde::Serialize, Clone)]
    #[serde(rename_all = "camelCase")]
    struct Meter<'a> {
        mic_peak: f32,
        app_peak: f32,
        output_peak: f32,
        active_app_pids: &'a [u32],
        last_error: Option<&'a str>,
    }
    fn emit(app: &AppHandle, status: &AudioMixStatus) {
        if let Err(err) = app.emit(
            "audio://mix-meter",
            Meter {
                mic_peak: status.mic_peak,
                app_peak: status.app_peak,
                output_peak: status.output_peak,
                active_app_pids: &status.active_app_pids,
                last_error: status.last_error.as_deref(),
            },
        ) {
            log::warn!("{err}");
        }
    }
    #[derive(Default)]
    struct Shared {
        stop: AtomicBool,
        status: Mutex<AudioMixStatus>,
        config: Mutex<AudioMixConfig>,
    }
    impl Shared {
        fn run(&self, app: &AppHandle, ready: mpsc::Sender<()>) -> WinResult<()> {
            let _com = wasapi::Apartment::new()?;
            let config = self.config.lock().clone();
            let mut graph = Graph::open(&config)?;
            *self.status.lock() = AudioMixStatus {
                running: true,
                active_app_pids: config.app_pids.clone(),
                config: Some(config),
                output_sample_rate: Some(graph.rate),
                ..Default::default()
            };
            let _ = ready.send(());
            let mut last = Instant::now();
            let mut peaks = [0.; 3];
            while !self.stop.load(Ordering::Acquire) {
                graph.tick(&self.config.lock(), &mut peaks)?;
                if last.elapsed() >= Duration::from_millis(100) {
                    let mut status = self.status.lock();
                    [status.mic_peak, status.app_peak, status.output_peak] = peaks;
                    let snapshot = status.clone();
                    drop(status);
                    emit(app, &snapshot);
                    peaks = [0.; 3];
                    last = Instant::now();
                }
                thread::sleep(Duration::from_millis(3));
            }
            Ok(())
        }
    }
    pub struct Engine {
        shared: Arc<Shared>,
        thread: JoinHandle<()>,
    }
    impl Engine {
        pub fn status(&self) -> AudioMixStatus {
            self.shared.status.lock().clone()
        }
        pub fn stop(self) {
            self.shared.stop.store(true, Ordering::Release);
            if self.thread.join().is_err() {
                log::error!("混音线程异常退出");
            }
        }
        fn start(app: AppHandle, config: AudioMixConfig) -> Result<Self, String> {
            let shared = Arc::new(Shared::default());
            *shared.config.lock() = config;
            let work = shared.clone();
            let (send, recv) = mpsc::channel();
            let thread = thread::Builder::new()
                .name("audio-mixer".into())
                .spawn(move || {
                    if let Err(err) = work.run(&app, send.clone()) {
                        let status = AudioMixStatus {
                            last_error: Some(err.to_string()),
                            ..Default::default()
                        };
                        *work.status.lock() = status.clone();
                        let _ = send.send(());
                        emit(&app, &status);
                    }
                })
                .map_err(|err| err.to_string())?;
            recv.recv().map_err(|err| err.to_string())?;
            let engine = Self { shared, thread };
            if let Some(err) = engine.status().last_error {
                engine.stop();
                return Err(err);
            }
            Ok(engine)
        }
    }
    pub fn configure(
        app: AppHandle,
        mut config: AudioMixConfig,
        update: bool,
    ) -> Result<AudioMixStatus, String> {
        config.app_pids.sort_unstable();
        config.app_pids.dedup();
        if config.app_pids.contains(&0)
            || config.output_device_id.is_empty()
            || config.monitor_device_id.as_ref() == Some(&config.output_device_id)
        {
            return Err("输出设备、监听设备或进程选择无效".into());
        }
        let mut engine = ENGINE.lock();
        if let Some(current) = engine.as_ref().filter(|item| item.status().running) {
            let mut previous = current.shared.config.lock();
            if previous.app_pids == config.app_pids
                && previous.output_device_id == config.output_device_id
                && previous.mic_device_id == config.mic_device_id
                && previous.monitor_device_id == config.monitor_device_id
            {
                *previous = config.clone();
                current.shared.status.lock().config = Some(config);
                return Ok(current.status());
            }
        } else if update {
            return Err("混音尚未启动".into());
        }
        if let Some(old) = engine.take() {
            old.stop();
        }
        let next = Engine::start(app, config)?;
        let status = next.status();
        *engine = Some(next);
        Ok(status)
    }
}
