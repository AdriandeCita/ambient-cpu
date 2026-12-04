//! Native audio output through ALSA. libasound is loaded at runtime with dlopen, so the build
//! needs no headers or crates and the binary still runs (falling back to a player pipe) where
//! libasound is missing. On PipeWire / PulseAudio desktops the ALSA "default" device is routed
//! to the sound server, so this one backend covers all three.
//!
//! Writes block until the device has room: that is the back-pressure that paces the main loop,
//! as the player pipe did.

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CStr, CString};
use std::io;

extern "C" {
    fn dlopen(file: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, sym: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

const RTLD_NOW: c_int = 2;
const SND_PCM_STREAM_PLAYBACK: c_int = 0;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const EINTR: c_long = 4;
const EAGAIN: c_long = 11;
const EPIPE: c_long = 32; // underrun
const ESTRPIPE: c_long = 86; // suspended

type Pcm = c_void;

type OpenFn = unsafe extern "C" fn(*mut *mut Pcm, *const c_char, c_int, c_int) -> c_int;
type SetParamsFn = unsafe extern "C" fn(*mut Pcm, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int;
type WriteiFn = unsafe extern "C" fn(*mut Pcm, *const c_void, c_ulong) -> c_long;
type RecoverFn = unsafe extern "C" fn(*mut Pcm, c_int, c_int) -> c_int;
type PcmFn = unsafe extern "C" fn(*mut Pcm) -> c_int;
type StrerrorFn = unsafe extern "C" fn(c_int) -> *const c_char;
type ErrorHandlerFn = unsafe extern "C" fn(Option<extern "C" fn()>) -> c_int;

struct Api {
    open: OpenFn,
    set_params: SetParamsFn,
    writei: WriteiFn,
    recover: RecoverFn,
    drop: PcmFn,
    drain: PcmFn,
    close: PcmFn,
    strerror: StrerrorFn,
    set_error_handler: ErrorHandlerFn,
}

fn load() -> Result<Api, String> {
    unsafe {
        let lib = CString::new("libasound.so.2").unwrap();
        let h = dlopen(lib.as_ptr(), RTLD_NOW);
        if h.is_null() {
            let e = dlerror();
            return Err(if e.is_null() { "cannot load libasound.so.2".into() } else { CStr::from_ptr(e).to_string_lossy().into_owned() });
        }
        let sym = |name: &str| -> Result<*mut c_void, String> {
            let c = CString::new(name).unwrap();
            let p = dlsym(h, c.as_ptr());
            if p.is_null() { Err(format!("libasound: missing {name}")) } else { Ok(p) }
        };
        Ok(Api {
            open: std::mem::transmute::<*mut c_void, OpenFn>(sym("snd_pcm_open")?),
            set_params: std::mem::transmute::<*mut c_void, SetParamsFn>(sym("snd_pcm_set_params")?),
            writei: std::mem::transmute::<*mut c_void, WriteiFn>(sym("snd_pcm_writei")?),
            recover: std::mem::transmute::<*mut c_void, RecoverFn>(sym("snd_pcm_recover")?),
            drop: std::mem::transmute::<*mut c_void, PcmFn>(sym("snd_pcm_drop")?),
            drain: std::mem::transmute::<*mut c_void, PcmFn>(sym("snd_pcm_drain")?),
            close: std::mem::transmute::<*mut c_void, PcmFn>(sym("snd_pcm_close")?),
            strerror: std::mem::transmute::<*mut c_void, StrerrorFn>(sym("snd_strerror")?),
            set_error_handler: std::mem::transmute::<*mut c_void, ErrorHandlerFn>(sym("snd_lib_error_set_handler")?),
        })
    }
}

extern "C" fn quiet() {}

pub struct Alsa {
    api: Api,
    pcm: *mut Pcm,
}

impl Alsa {
    /// Open `device` for s16le stereo at `rate`. The buffer holds `latency_us`; ALSA splits it
    /// into four periods, so a latency of at least four blocks means about one wakeup per block.
    pub fn open(device: &str, rate: u32, latency_us: u32) -> Result<Alsa, String> {
        let api = load()?;
        let name = CString::new(device).map_err(|_| "bad device name".to_string())?;
        let err = |api: &Api, what: &str, e: c_int| {
            let msg = unsafe { CStr::from_ptr((api.strerror)(e)) }.to_string_lossy().into_owned();
            format!("{what} '{device}': {msg}")
        };
        let mut pcm = std::ptr::null_mut();
        // alsa-lib prints its own multi-line errors (e.g. no sound card); we report one line instead.
        // The handler type is variadic in C; a no-op that reads no arguments is safe to call that way.
        unsafe { (api.set_error_handler)(Some(quiet)) };
        let e = unsafe { (api.open)(&mut pcm, name.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) };
        unsafe { (api.set_error_handler)(None) }; // back to alsa-lib's default printer
        if e < 0 {
            return Err(err(&api, "cannot open ALSA device", e));
        }
        let e = unsafe { (api.set_params)(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED, 2, rate, 1, latency_us) };
        if e < 0 {
            let msg = err(&api, "cannot configure ALSA device", e);
            unsafe { (api.close)(pcm) };
            return Err(msg);
        }
        Ok(Alsa { api, pcm })
    }
}

impl Alsa {
    /// Play out what is buffered (e.g. a fade-out), then close.
    pub fn drain(&mut self) {
        unsafe { (self.api.drain)(self.pcm) }; // Drop then closes
    }
}

impl io::Write for Alsa {
    /// Writes every frame (blocking), recovering from underruns and suspend.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let frames = buf.len() / 4;
        let mut done = 0;
        while done < frames {
            let p = buf[done * 4..].as_ptr() as *const c_void;
            let r = unsafe { (self.api.writei)(self.pcm, p, (frames - done) as c_ulong) };
            if r >= 0 {
                done += r as usize;
                continue;
            }
            if crate::sys::stopped() {
                break; // Ctrl-C interrupted the wait; the main loop exits next
            }
            if matches!(-r, EINTR | EAGAIN | EPIPE | ESTRPIPE) && unsafe { (self.api.recover)(self.pcm, r as c_int, 1) } == 0 {
                continue;
            }
            let msg = unsafe { CStr::from_ptr((self.api.strerror)(r as c_int)) }.to_string_lossy().into_owned();
            return Err(io::Error::other(format!("ALSA write: {msg}")));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Alsa {
    fn drop(&mut self) {
        unsafe {
            (self.api.drop)(self.pcm); // stop now, don't play out the buffer
            (self.api.close)(self.pcm);
        }
    }
}
