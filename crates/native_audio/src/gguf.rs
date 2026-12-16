//! Minimal bindings for audio.cpp C ABI 0.7 (include/audiocpp.h).
//! Only the isolated Rust inference process loads this library. Handles are
//! thread-local and die in reverse construction order before process exit.
use crate::{Model, Request, write_audio};
use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

type Ptr = *mut c_void;
type Const = *const c_void;
type Str = *const c_char;
type Free = unsafe extern "C" fn(Ptr);
#[repr(C)]
struct Config {
    family: Str,
    config_id: Str,
    weight_id: Str,
    spec: Str,
}
#[repr(C)]
struct Backend {
    backend: Str,
    device: c_int,
    threads: c_int,
}

struct Handle(Ptr, Free);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Each successful create call produces one uniquely owned
        // opaque handle, paired here with its corresponding destructor.
        unsafe { (self.1)(self.0) }
    }
}

pub fn library_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DAW_AUDIOCPP") {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute(),
            "DAW_AUDIOCPP должен быть абсолютным путём к библиотеке"
        );
        return Ok(path);
    }
    Ok(std::env::current_exe()?.with_file_name(libloading::library_filename("audiocpp")))
}

macro_rules! api {
    ($($name:ident ($($arg:ty),*) -> $out:ty;)*)=>{
        struct Api { $($name:unsafe extern "C" fn($($arg),*) -> $out,)* }
        impl Api {
            unsafe fn resolve(lib:&Library)->Result<Self>{
                // SAFETY: The caller checked the ABI before resolving these symbols.
                Ok(Self { $($name: unsafe{*lib.get(concat!("audiocpp_",stringify!($name),"\0").as_bytes())?},)* })
            }
        }
    }
}
api! {
    last_error()->Str;
    registry_create(Str,*mut Ptr)->c_int;
    registry_free(Ptr)->();
    model_load(Ptr,Str,*const Config,Const,*mut Ptr)->c_int;
    model_free(Ptr)->();
    options_create()->Ptr;
    options_set(Ptr,Str,Str)->c_int;
    options_free(Ptr)->();
    session_create(Const,Str,Str,*const Backend,Const,*mut Ptr)->c_int;
    session_free(Ptr)->();
    request_create()->Ptr;
    request_free(Ptr)->();
    request_set_text(Ptr,Str,Str)->c_int;
    request_set_option(Ptr,Str,Str)->c_int;
    request_set_audio(Ptr,*const f32,usize,c_int,c_int)->c_int;
    session_run(Ptr,Const,*mut Ptr)->c_int;
    result_free(Ptr)->();
    result_audio(Const,*mut *const f32,*mut usize,*mut c_int,*mut c_int)->c_int;
    result_named_audio_count(Const)->usize;
    result_named_audio(Const,usize,*mut Str,*mut *const f32,*mut usize,*mut c_int,*mut c_int)->c_int;
}

impl Api {
    fn check(&self, status: c_int) -> Result<()> {
        if status != 0 {
            // SAFETY: last_error is a non-null thread-local C string valid
            // until the very next call. Copy it before releasing any handles.
            let error = unsafe { CStr::from_ptr((self.last_error)()) }
                .to_string_lossy()
                .into_owned();
            bail!("audio.cpp ({status}) · {error}");
        }
        Ok(())
    }
    fn create(&self, free: Free, init: impl FnOnce(*mut Ptr) -> c_int) -> Result<Handle> {
        let mut p = null_mut();
        self.check(init(&mut p))?;
        ensure!(!p.is_null(), "Пустой дескриптор audio.cpp");
        Ok(Handle(p, free))
    }
}

pub(super) fn run(model: Model, path: &Path, job: &Request, folder: &Path) -> Result<()> {
    let libpath = library_path()?;
    // SAFETY: Runtime code is only loaded from a trusted absolute installation
    // path, never from a model package. Like OpenMP, it must stay mapped through
    // process teardown. This process handles exactly one request.
    let api = unsafe {
        let lib =
            Box::leak(Box::new(Library::new(&libpath).with_context(|| {
                format!("Не удалось загрузить {}", libpath.display())
            })?));
        let version = lib.get::<unsafe extern "C" fn() -> u32>(b"audiocpp_abi_version\0")?();
        ensure!(
            (0x700..0x10000).contains(&version),
            "Нужен audio.cpp ABI 0.7 или новее в серии 0.x"
        );
        Api::resolve(lib)?
    };
    let family = CString::new(model.family)?;
    let config = Config {
        family: family.as_ptr(),
        config_id: null(),
        weight_id: null(),
        spec: null(),
    };
    let weights = CString::new(path.to_str().context("Путь к весам должен быть UTF-8")?)?;
    let task = if model.separation() { c"sep" } else { c"gen" };
    let threads =
        std::thread::available_parallelism().map_or(1, |v| v.get().saturating_sub(1).clamp(1, 8));
    let backend = Backend {
        backend: if job.cpu { c"cpu" } else { c"best" }.as_ptr(),
        device: 0,
        threads: threads as i32,
    };

    // SAFETY: the C API copies text, options and PCM. All pointers refer to
    // live storage for the duration of their calls. Registry outlives model,
    // model outlives session, result outlives every sample read.
    unsafe {
        let registry = api.create(api.registry_free, |p| (api.registry_create)(null(), p))?;
        let loaded = api.create(api.model_free, |p| {
            (api.model_load)(registry.0, weights.as_ptr(), &config, null(), p)
        })?;
        // The default 128-frame decoder tile can exhaust a 16 GiB CPU
        // host even on a short Flash vocal. Keep the 32-frame overlap and
        // use the smaller tile supported by the pinned ACE Music backend.
        let options = if model.family == "ace_music" {
            let raw = (api.options_create)();
            ensure!(
                !raw.is_null(),
                "Недостаточно памяти для параметров ACE Music"
            );
            let options = Handle(raw, api.options_free);
            api.check((api.options_set)(
                options.0,
                c"decoder_tile_frames".as_ptr(),
                c"64".as_ptr(),
            ))?;
            Some(options)
        } else {
            None
        };
        let session = api.create(api.session_free, |p| {
            (api.session_create)(
                loaded.0,
                task.as_ptr(),
                c"offline".as_ptr(),
                &backend,
                options.as_ref().map_or(null(), |opts| opts.0.cast_const()),
                p,
            )
        })?;
        let raw = (api.request_create)();
        ensure!(!raw.is_null(), "Недостаточно памяти для запроса");
        let req = Handle(raw, api.request_free);
        if let Some(path) = &job.input {
            let clip = audio_engine::load_wav(path, 44_100)?;
            let frames = clip.frames();
            // The playback resampler rounds up to keep the very last sample.
            // A standalone stem should use the nearest frame at the model rate.
            let (n, rate) = clip.source_length();
            let nearest = (n as f64 * 44_100. / f64::from(rate)).round() as usize;
            let frames = &frames[..nearest.clamp(1, frames.len())];
            ensure!(
                frames.len() <= 44_100 * if model.separation() { 300 } else { 30 },
                "Исходный WAV слишком длинный. Для вариации доступно до 30 с, для стемов до 5 минут"
            );
            api.check((api.request_set_audio)(
                req.0,
                frames.as_ptr().cast(),
                frames.len(),
                44_100,
                2,
            ))?;
        }
        if !model.separation() {
            let text = CString::new(job.prompt.as_str())?;
            api.check((api.request_set_text)(req.0, text.as_ptr(), null()))?;
            let set = |k: &CStr, v: &str| -> Result<()> {
                let value = CString::new(v)?;
                api.check((api.request_set_option)(req.0, k.as_ptr(), value.as_ptr()))
            };
            set(c"duration_sec", &job.inference_duration(model).to_string())?;
            let controls = &job.generation;
            if let Some(n) = controls.steps {
                let key = if model.family == "moss_soundeffect" {
                    c"num_steps"
                } else {
                    c"num_inference_steps"
                };
                set(key, &n.to_string())?;
            }
            if let Some(lang) = &controls.language
                && lang != "auto"
            {
                set(c"language", lang)?;
            }
            if model.family == "ace_step" {
                set(c"bpm", &job.bpm.round().to_string())?;
            }
            if let Some(negative) = &controls.negative_prompt {
                set(c"negative_prompt", negative)?;
                if model.family == "stable_audio" {
                    // audio.cpp skips the entire negative branch at CFG 1.
                    set(c"guidance_scale", "1.2")?;
                }
            }
            if let Some(strength) = controls.variation {
                set(c"audio_input_kind", "init_audio")?;
                set(c"init_noise_level", &strength.to_string())?;
            }
            set(c"seed", &job.seed.to_string())?;
            if !job.lyrics.trim().is_empty() {
                set(c"lyrics", &job.lyrics)?;
            }
        }
        let result = api.create(api.result_free, |p| (api.session_run)(session.0, req.0, p))?;
        let stems = (api.result_named_audio_count)(result.0);
        if model.separation() {
            ensure!(stems == 4, "Ожидалось четыре стема, получено {stems}");
        }
        for i in 0..if model.separation() { stems } else { 1 } {
            let mut data = null();
            let (mut frames, mut rate, mut channels) = (0, 0, 0);
            let name = if model.separation() {
                let mut id = null();
                api.check((api.result_named_audio)(
                    result.0,
                    i,
                    &mut id,
                    &mut data,
                    &mut frames,
                    &mut rate,
                    &mut channels,
                ))?;
                ensure!(!id.is_null(), "Неизвестный стем");
                let label = CStr::from_ptr(id).to_str()?;
                if job.generation.vocals_only && label != "vocals" {
                    continue;
                }
                ensure!(
                    label.len() <= 48
                        && label
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "Неизвестное имя стема"
                );
                format!("{}-{label}", i + 1)
            } else {
                api.check((api.result_audio)(
                    result.0,
                    &mut data,
                    &mut frames,
                    &mut rate,
                    &mut channels,
                ))?;
                "mix".to_owned()
            };
            ensure!(
                !data.is_null()
                    && (1..=29_040_000).contains(&frames)
                    && (1..=2).contains(&channels)
                    && (8000..=384000).contains(&rate),
                "Неверный формат аудио модели"
            );
            let pcm = std::slice::from_raw_parts(data, frames * channels as usize);
            let mut adjusted;
            let peak = pcm.iter().fold(0f32, |max, x| max.max(x.abs()));
            let adjust_length =
                job.generation.bars.is_some() || job.inference_duration(model) > job.duration();
            let pcm = if adjust_length || (!model.separation() && peak > 1.) {
                // Keep transients intact instead of hard clipping generated mixes.
                adjusted = pcm.to_vec();
                if peak > 1. {
                    for sample in &mut adjusted {
                        *sample *= 0.98 / peak;
                    }
                }
                if adjust_length {
                    job.align_mix(&mut adjusted, rate as u32, channels as usize);
                }
                &adjusted[..]
            } else {
                pcm
            };
            write_audio(
                &folder.join(format!("{name}.wav")),
                pcm,
                rate as u32,
                channels as u16,
            )?;
        }
    }
    Ok(())
}
