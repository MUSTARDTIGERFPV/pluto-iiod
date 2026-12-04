// SPDX-License-Identifier: GPL-2.0-only
//! The board's own libiio 0.x, loaded with dlopen. It is used the way iiod uses it, as the model of the context
//! (XML, devices, channels, data formats) and for attribute access, so the answers to PRINT/READ/WRITE are exactly
//! what stock iiod gives. Buffers are not taken from it: the data path is in `blockbuf`.
#![allow(non_camel_case_types)]
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::io;

pub type Ctx = c_void;
pub type Dev = c_void;
pub type Chn = c_void;

#[repr(C)]
pub struct DataFormat {
    pub length: c_uint,
    pub bits: c_uint,
    pub shift: c_uint,
    pub is_signed: bool,
    pub is_fully_defined: bool,
    pub is_be: bool,
    pub with_scale: bool,
    pub scale: f64,
    pub repeat: c_uint,
}

macro_rules! api {
    ($($name:ident : fn($($a:ty),*) -> $r:ty;)*) => {
        pub struct Api { $(pub $name: unsafe extern "C" fn($($a),*) -> $r,)* }
        impl Api {
            unsafe fn load(h: *mut c_void) -> io::Result<Api> {
                Ok(Api { $($name: {
                    let n = CString::new(stringify!($name)).unwrap();
                    let p = unsafe { libc::dlsym(h, n.as_ptr()) };
                    if p.is_null() {
                        return Err(io::Error::other(format!("libiio has no {}", stringify!($name))));
                    }
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($a),*) -> $r>(p) }
                },)* })
            }
        }
    };
}

api! {
    iio_create_local_context: fn() -> *mut Ctx;
    iio_context_destroy: fn(*mut Ctx) -> ();
    iio_context_get_devices_count: fn(*const Ctx) -> c_uint;
    iio_context_get_xml: fn(*const Ctx) -> *const c_char;
    iio_context_find_device: fn(*const Ctx, *const c_char) -> *mut Dev;
    iio_device_get_id: fn(*const Dev) -> *const c_char;
    iio_device_get_name: fn(*const Dev) -> *const c_char;
    iio_device_get_channels_count: fn(*const Dev) -> c_uint;
    iio_device_get_channel: fn(*const Dev, c_uint) -> *mut Chn;
    iio_device_find_channel: fn(*const Dev, *const c_char, bool) -> *mut Chn;
    iio_channel_get_id: fn(*const Chn) -> *const c_char;
    iio_channel_is_output: fn(*const Chn) -> bool;
    iio_channel_get_index: fn(*const Chn) -> c_long;
    iio_channel_get_data_format: fn(*const Chn) -> *const DataFormat;
    iio_device_attr_read: fn(*const Dev, *const c_char, *mut c_char, usize) -> isize;
    iio_device_attr_write_raw: fn(*const Dev, *const c_char, *const c_void, usize) -> isize;
    iio_device_debug_attr_read: fn(*const Dev, *const c_char, *mut c_char, usize) -> isize;
    iio_device_debug_attr_write_raw: fn(*const Dev, *const c_char, *const c_void, usize) -> isize;
    iio_device_buffer_attr_read: fn(*const Dev, *const c_char, *mut c_char, usize) -> isize;
    iio_device_buffer_attr_write_raw: fn(*const Dev, *const c_char, *const c_void, usize) -> isize;
    iio_channel_attr_read: fn(*const Chn, *const c_char, *mut c_char, usize) -> isize;
    iio_channel_attr_write_raw: fn(*const Chn, *const c_char, *const c_void, usize) -> isize;
    iio_device_get_trigger: fn(*const Dev, *mut *const Dev) -> c_int;
    iio_device_set_trigger: fn(*const Dev, *const Dev) -> c_int;
    iio_library_get_version: fn(*mut c_uint, *mut c_uint, *mut c_char) -> ();
}

/// One channel as iiod numbers it: `number` is its position in libiio's channel list (the bit in OPEN's mask).
#[derive(Clone, Debug)]
pub struct ChanInfo {
    pub number: usize,
    pub id: String,
    pub output: bool,
    pub index: i64,     // scan index, <0 if not a scan element
    pub bytes: usize,   // storage bytes of one sample of this channel (length/8 * repeat)
}

pub struct Iio {
    pub api: Api,
    pub ctx: *mut Ctx,
    pub xml: String,
    pub version: String,
}
// libiio's local context is read-only after creation; attribute access goes to sysfs per call, as in iiod.
unsafe impl Send for Iio {}
unsafe impl Sync for Iio {}

// Reached only when the last Arc is gone (see ctl.rs), so nothing can still hold a device or channel pointer.
impl Drop for Iio {
    fn drop(&mut self) {
        unsafe { (self.api.iio_context_destroy)(self.ctx) };
    }
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

impl Iio {
    pub fn open() -> io::Result<Iio> {
        let lib = CString::new("libiio.so.0").unwrap();
        let h = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_NOW) };
        if h.is_null() {
            return Err(io::Error::other("dlopen libiio.so.0 failed"));
        }
        let api = unsafe { Api::load(h)? };
        let ctx = unsafe { (api.iio_create_local_context)() };
        if ctx.is_null() {
            return Err(io::Error::last_os_error());
        }
        let xml = cstr(unsafe { (api.iio_context_get_xml)(ctx) });
        let (mut maj, mut min, mut git) = (0, 0, [0 as c_char; 8]);
        unsafe { (api.iio_library_get_version)(&mut maj, &mut min, git.as_mut_ptr()) };
        git[7] = 0;
        // iiod: "%u.%u.%-7.7s\n"
        let version = format!("{maj}.{min}.{:<7.7}\n", cstr(git.as_ptr()));
        Ok(Iio { api, ctx, xml, version })
    }

    pub fn ndevices(&self) -> u32 {
        unsafe { (self.api.iio_context_get_devices_count)(self.ctx) }
    }

    /// iiod's lexer: iio_context_find_device (id, label or name).
    pub fn find_dev(&self, word: &str) -> *mut Dev {
        let w = CString::new(word).unwrap_or_default();
        unsafe { (self.api.iio_context_find_device)(self.ctx, w.as_ptr()) }
    }
    pub fn dev_id(&self, d: *const Dev) -> String {
        cstr(unsafe { (self.api.iio_device_get_id)(d) })
    }
    pub fn dev_name(&self, d: *const Dev) -> String {
        cstr(unsafe { (self.api.iio_device_get_name)(d) })
    }
    pub fn find_chn(&self, d: *const Dev, id: &str, output: bool) -> *mut Chn {
        let w = CString::new(id).unwrap_or_default();
        unsafe { (self.api.iio_device_find_channel)(d, w.as_ptr(), output) }
    }
    pub fn channels(&self, d: *const Dev) -> Vec<ChanInfo> {
        let n = unsafe { (self.api.iio_device_get_channels_count)(d) };
        (0..n)
            .map(|i| unsafe {
                let c = (self.api.iio_device_get_channel)(d, i);
                let f = &*(self.api.iio_channel_get_data_format)(c);
                ChanInfo {
                    number: i as usize,
                    id: cstr((self.api.iio_channel_get_id)(c)),
                    output: (self.api.iio_channel_is_output)(c),
                    index: (self.api.iio_channel_get_index)(c) as i64,
                    bytes: (f.length as usize / 8) * f.repeat.max(1) as usize,
                }
            })
            .collect()
    }
}

pub fn test_bit(mask: &[u32], n: usize) -> bool {
    mask.get(n / 32).is_some_and(|w| w >> (n % 32) & 1 == 1)
}

/// Sample size for a mask: a transcription of libiio 0.26 iio_device_get_sample_size_mask, quirks included.
pub fn sample_size(chans: &[ChanInfo], mask: &[u32]) -> usize {
    let (mut size, mut largest) = (0usize, 1usize);
    let mut prev: Option<i64> = None;
    for c in chans {
        if c.index < 0 {
            break;
        }
        if !test_bit(mask, c.number) {
            continue;
        }
        if prev == Some(c.index) {
            continue;
        }
        let l = c.bytes.max(1);
        largest = largest.max(l);
        if size % l != 0 {
            size += 2 * l - size % l;
        } else {
            size += l;
        }
        prev = Some(c.index);
    }
    if size % largest != 0 {
        size += largest - size % largest;
    }
    size
}
