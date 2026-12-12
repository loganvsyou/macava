//! Native system-audio capture with a CoreAudio process tap (macOS 14.2+).
//!
//! A global stereo tap mirrors everything the system plays. CoreAudio only
//! delivers tap audio through a device, so the tap is wrapped in a private
//! aggregate device and read with an IOProc. Nothing is muted or rerouted.

use crate::audio::Ring;
use anyhow::{bail, Context, Result};
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

type AudioObjectID = u32;
type OSStatus = i32;
type IOProcID = *mut c_void;
type IOProc = extern "C" fn(
    AudioObjectID,
    *const c_void,
    *const AudioBufferList,
    *const c_void,
    *mut AudioBufferList,
    *const c_void,
    *mut c_void,
) -> OSStatus;

type ListenerProc = extern "C" fn(AudioObjectID, u32, *const PropertyAddress, *mut c_void) -> OSStatus;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
#[derive(Default)]
struct StreamDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const SYSTEM_OBJECT: AudioObjectID = 1;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const PROP_DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
const PROP_DEVICE_UID: u32 = fourcc(b"uid ");
const PROP_TAP_FORMAT: u32 = fourcc(b"tfmt");
const PROP_NOMINAL_RATE: u32 = fourcc(b"nsrt");
const FORMAT_LINEAR_PCM: u32 = fourcc(b"lpcm");
const FLAG_IS_FLOAT: u32 = 1;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioHardwareCreateProcessTap(desc: *const AnyObject, out: *mut AudioObjectID) -> OSStatus;
    fn AudioHardwareDestroyProcessTap(id: AudioObjectID) -> OSStatus;
    fn AudioHardwareCreateAggregateDevice(desc: CFDictionaryRef, out: *mut AudioObjectID) -> OSStatus;
    fn AudioHardwareDestroyAggregateDevice(id: AudioObjectID) -> OSStatus;
    fn AudioObjectGetPropertyData(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
    fn AudioDeviceCreateIOProcID(
        dev: AudioObjectID,
        proc_: IOProc,
        client: *mut c_void,
        out: *mut IOProcID,
    ) -> OSStatus;
    fn AudioDeviceDestroyIOProcID(dev: AudioObjectID, id: IOProcID) -> OSStatus;
    fn AudioDeviceStart(dev: AudioObjectID, id: IOProcID) -> OSStatus;
    fn AudioDeviceStop(dev: AudioObjectID, id: IOProcID) -> OSStatus;
    fn AudioObjectAddPropertyListener(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OSStatus;
    fn AudioObjectRemovePropertyListener(
        id: AudioObjectID,
        addr: *const PropertyAddress,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OSStatus;
}

/// Each tap's aggregate device needs a unique UID, even within one process.
static NEXT_TAP: AtomicU32 = AtomicU32::new(0);

fn check(status: OSStatus, what: &str) -> Result<()> {
    if status != 0 {
        let code = status.to_be_bytes();
        let shown = if code.iter().all(|b| b.is_ascii_graphic()) {
            format!("'{}'", String::from_utf8_lossy(&code))
        } else {
            status.to_string()
        };
        bail!("{what} failed (OSStatus {shown})");
    }
    Ok(())
}

unsafe fn get_property<T>(id: AudioObjectID, selector: u32, out: &mut T) -> OSStatus {
    let addr = PropertyAddress { selector, scope: SCOPE_GLOBAL, element: 0 };
    let mut size = std::mem::size_of::<T>() as u32;
    AudioObjectGetPropertyData(id, &addr, 0, std::ptr::null(), &mut size, out as *mut T as *mut c_void)
}

pub struct SystemTap {
    tap: AudioObjectID,
    device: AudioObjectID,
    proc_id: IOProcID,
    // Kept alive for as long as the IOProc may run; it holds a raw pointer to it.
    _ring: Arc<Mutex<Ring>>,
    /// Set from CoreAudio's notification thread when the default output
    /// device or its sample rate changes; the tap must then be rebuilt.
    changed: Arc<AtomicBool>,
    listeners: Vec<(AudioObjectID, u32)>,
    pub sample_rate: u32,
}

impl SystemTap {
    pub fn start(ring: Arc<Mutex<Ring>>) -> Result<Self> {
        let mut this = SystemTap {
            tap: 0,
            device: 0,
            proc_id: std::ptr::null_mut(),
            _ring: ring,
            changed: Arc::new(AtomicBool::new(false)),
            listeners: Vec::new(),
            sample_rate: 0,
        };
        // On any error below, Drop tears down whatever was created so far.
        unsafe { this.setup()? };
        Ok(this)
    }

    /// True once the output device (or its sample rate) has changed.
    pub fn changed(&self) -> bool {
        self.changed.load(Ordering::Acquire)
    }

    unsafe fn listen(&mut self, id: AudioObjectID, selector: u32) -> Result<()> {
        let addr = PropertyAddress { selector, scope: SCOPE_GLOBAL, element: 0 };
        let client = Arc::as_ptr(&self.changed) as *mut c_void;
        check(AudioObjectAddPropertyListener(id, &addr, on_change, client), "adding device listener")?;
        self.listeners.push((id, selector));
        Ok(())
    }

    unsafe fn setup(&mut self) -> Result<()> {
        let tap_uid = self.create_tap()?;

        let mut fmt = StreamDescription::default();
        check(get_property(self.tap, PROP_TAP_FORMAT, &mut fmt), "reading tap format")?;
        if fmt.format_id != FORMAT_LINEAR_PCM
            || fmt.format_flags & FLAG_IS_FLOAT == 0
            || fmt.bits_per_channel != 32
        {
            bail!("unexpected tap format (id {:#x}, flags {:#x}, {} bits)", fmt.format_id, fmt.format_flags, fmt.bits_per_channel);
        }
        self.sample_rate = fmt.sample_rate as u32;

        let mut output: AudioObjectID = 0;
        check(get_property(SYSTEM_OBJECT, PROP_DEFAULT_OUTPUT, &mut output), "finding default output")?;
        self.listen(SYSTEM_OBJECT, PROP_DEFAULT_OUTPUT)?;
        self.listen(output, PROP_NOMINAL_RATE)?;
        let mut uid_ref: CFStringRef = std::ptr::null();
        check(get_property(output, PROP_DEVICE_UID, &mut uid_ref), "reading output device UID")?;
        if uid_ref.is_null() {
            bail!("default output device has no UID");
        }
        let output_uid = CFString::wrap_under_create_rule(uid_ref);

        let key = |k: &str| CFString::new(k).as_CFType();
        let yes = CFBoolean::true_value().as_CFType();
        let no = CFBoolean::false_value().as_CFType();
        let sub_device = CFDictionary::from_CFType_pairs(&[(key("uid"), output_uid.as_CFType())]);
        let sub_tap = CFDictionary::from_CFType_pairs(&[
            (key("uid"), CFString::new(&tap_uid).as_CFType()),
            (key("drift"), yes.clone()),
        ]);
        let agg_uid = format!(
            "macava-tap-{}-{}",
            std::process::id(),
            NEXT_TAP.fetch_add(1, Ordering::Relaxed)
        );
        let desc: CFDictionary<CFType, CFType> = CFDictionary::from_CFType_pairs(&[
            (key("name"), CFString::new("macava system tap").as_CFType()),
            (key("uid"), CFString::new(&agg_uid).as_CFType()),
            (key("master"), output_uid.as_CFType()),
            (key("private"), yes.clone()),
            (key("stacked"), no),
            (key("tapautostart"), yes),
            (key("subdevices"), CFArray::from_CFTypes(&[sub_device.as_CFType()]).as_CFType()),
            (key("taps"), CFArray::from_CFTypes(&[sub_tap.as_CFType()]).as_CFType()),
        ]);
        check(
            AudioHardwareCreateAggregateDevice(desc.as_concrete_TypeRef(), &mut self.device),
            "creating aggregate device",
        )?;

        let client = Arc::as_ptr(&self._ring) as *mut c_void;
        check(AudioDeviceCreateIOProcID(self.device, io_proc, client, &mut self.proc_id), "creating IOProc")?;
        check(AudioDeviceStart(self.device, self.proc_id), "starting capture")?;
        Ok(())
    }

    /// Create a global stereo tap of all processes; returns the tap's UUID string.
    unsafe fn create_tap(&mut self) -> Result<String> {
        let Some(cls) = AnyClass::get(c"CATapDescription") else {
            bail!("CATapDescription not found: system audio capture needs macOS 14.2 or newer");
        };
        let exclude: CFArray<CFType> = CFArray::from_CFTypes(&[]);
        let exclude = exclude.as_concrete_TypeRef() as *const AnyObject; // toll-free bridged NSArray
        let alloc: Allocated<AnyObject> = msg_send![cls, alloc];
        let desc: Option<Retained<AnyObject>> =
            msg_send![alloc, initStereoGlobalTapButExcludeProcesses: exclude];
        let desc = desc.context("CATapDescription init returned nil")?;
        let _: () = msg_send![&*desc, setPrivate: true];

        check(AudioHardwareCreateProcessTap(&*desc, &mut self.tap), "creating process tap")?;

        let uuid: *const AnyObject = msg_send![&*desc, UUID];
        let uuid_str: *const AnyObject = msg_send![uuid, UUIDString];
        if uuid_str.is_null() {
            bail!("tap has no UUID");
        }
        Ok(CFString::wrap_under_get_rule(uuid_str as CFStringRef).to_string())
    }
}

impl Drop for SystemTap {
    fn drop(&mut self) {
        unsafe {
            // Removing a listener waits for any in-flight callback, so the
            // `changed` pointer stays valid until this returns.
            let client = Arc::as_ptr(&self.changed) as *mut c_void;
            for &(id, selector) in &self.listeners {
                let addr = PropertyAddress { selector, scope: SCOPE_GLOBAL, element: 0 };
                AudioObjectRemovePropertyListener(id, &addr, on_change, client);
            }
            if !self.proc_id.is_null() {
                AudioDeviceStop(self.device, self.proc_id);
                AudioDeviceDestroyIOProcID(self.device, self.proc_id);
            }
            if self.device != 0 {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
            if self.tap != 0 {
                AudioHardwareDestroyProcessTap(self.tap);
            }
        }
    }
}

extern "C" fn on_change(
    _id: AudioObjectID,
    _count: u32,
    _addrs: *const PropertyAddress,
    client: *mut c_void,
) -> OSStatus {
    if !client.is_null() {
        unsafe { &*(client as *const AtomicBool) }.store(true, Ordering::Release);
    }
    0
}

/// Runs on CoreAudio's realtime thread: downmix float frames into the ring.
extern "C" fn io_proc(
    _device: AudioObjectID,
    _now: *const c_void,
    input: *const AudioBufferList,
    _input_time: *const c_void,
    _output: *mut AudioBufferList,
    _output_time: *const c_void,
    client: *mut c_void,
) -> OSStatus {
    if input.is_null() || client.is_null() {
        return 0;
    }
    let ring = unsafe { &*(client as *const Mutex<Ring>) };
    let buffers = unsafe {
        std::slice::from_raw_parts((*input).buffers.as_ptr(), (*input).count as usize)
    };
    let mut channels = 0usize;
    let mut frames = usize::MAX;
    for b in buffers {
        if b.data.is_null() || b.channels == 0 {
            continue;
        }
        channels += b.channels as usize;
        frames = frames.min(b.byte_size as usize / 4 / b.channels as usize);
    }
    if channels == 0 || frames == usize::MAX {
        return 0;
    }
    let inv = 1.0 / channels as f32;
    let Ok(mut r) = ring.lock() else { return 0 };
    for f in 0..frames {
        let mut sum = 0.0f32;
        for b in buffers {
            if b.data.is_null() || b.channels == 0 {
                continue;
            }
            let ch = b.channels as usize;
            let data = b.data as *const f32;
            for c in 0..ch {
                sum += unsafe { *data.add(f * ch + c) };
            }
        }
        r.push(sum * inv);
    }
    0
}
