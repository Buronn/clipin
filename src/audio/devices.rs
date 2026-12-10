//! Audio endpoint enumeration (MMDevice API).

use anyhow::{Context, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, EDataFlow, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
    eConsole,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

pub fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("cannot create IMMDeviceEnumerator")
}

/// Active capture devices (microphones, line-in, virtual cables).
/// COM must be initialized on the calling thread.
pub fn list_microphones() -> Result<Vec<AudioDevice>> {
    let enumerator = enumerator()?;
    let collection = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) }
        .context("EnumAudioEndpoints failed")?;
    let count = unsafe { collection.GetCount() }.context("GetCount failed")?;
    let mut devices = Vec::with_capacity(count as usize);
    for i in 0..count {
        let device = unsafe { collection.Item(i) }.context("IMMDeviceCollection::Item failed")?;
        devices.push(AudioDevice {
            id: device_id(&device)?,
            name: friendly_name(&device).unwrap_or_else(|| "Unknown device".into()),
        });
    }
    Ok(devices)
}

pub fn default_device(flow: EDataFlow) -> Result<IMMDevice> {
    unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole) }
        .context("no default audio device")
}

pub fn device_id(device: &IMMDevice) -> Result<String> {
    let id = unsafe { device.GetId() }.context("IMMDevice::GetId failed")?;
    let text = unsafe { id.to_string() }.context("device id is not valid UTF-16");
    unsafe { CoTaskMemFree(Some(id.0 as *const _)) };
    text
}

pub fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let text = unsafe { PropVariantToStringAlloc(&value) }.ok();
    let _ = unsafe { PropVariantClear(&mut value) };
    let text = text?;
    let name = unsafe { text.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(text.0 as *const _)) };
    name
}
