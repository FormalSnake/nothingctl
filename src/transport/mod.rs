//! The Bluetooth side: BlueZ on Linux, Winsock on Windows, a stub that errors
//! everywhere else.

use std::time::Duration;

use anyhow::{anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::protocol::frame::hex;
use crate::protocol::model::Model;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{list, open};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{list, open};

#[cfg(not(any(target_os = "linux", windows)))]
mod stub;
#[cfg(not(any(target_os = "linux", windows)))]
pub use stub::{list, open};

const MODEL_ID_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, serde::Serialize)]
pub struct DeviceInfo {
    pub address: String,
    pub name: String,
    pub connected: bool,
}

pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

pub struct Connection {
    pub device: DeviceInfo,
    pub model: &'static Model,
    pub model_id: String,
    pub stream: Box<dyn IoStream>,
    /// Keeps the platform session (BlueZ profile registration) alive for as
    /// long as the stream is in use.
    pub _guard: Box<dyn Send>,
}

/// The device answered with a model id that has no verified table, or offers
/// no Fast Pair service to read one from. Nothing was sent to it.
#[derive(Debug)]
pub struct UnsupportedModel {
    pub model_id: Option<String>,
    pub address: String,
}

impl std::fmt::Display for UnsupportedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let supported = crate::protocol::model::MODELS
            .iter()
            .map(|m| format!("{} {}", m.base, m.name))
            .collect::<Vec<_>>()
            .join(", ");
        match &self.model_id {
            Some(id) => write!(
                f,
                "model id {id} on {} is not supported (supported: {supported}); nothing was sent",
                self.address
            ),
            None => write!(
                f,
                "{} lists no Fast Pair service, so its model cannot be identified (supported: {supported}); nothing was sent",
                self.address
            ),
        }
    }
}

impl std::error::Error for UnsupportedModel {}

/// Picks the device: the given address, or the only connected one.
pub fn select(devices: Vec<DeviceInfo>, address: Option<&str>) -> anyhow::Result<DeviceInfo> {
    if let Some(addr) = address {
        return devices
            .into_iter()
            .find(|d| d.address.eq_ignore_ascii_case(addr))
            .ok_or_else(|| anyhow::anyhow!("{addr} is not a paired Nothing device (see `nothingctl list`)"));
    }
    let mut connected: Vec<DeviceInfo> = devices.into_iter().filter(|d| d.connected).collect();
    match connected.len() {
        0 => anyhow::bail!("no Nothing device is connected"),
        1 => Ok(connected.remove(0)),
        n => anyhow::bail!("{n} Nothing devices are connected, pick one with -d"),
    }
}

/// Takes whole Fast Pair messages (group, code, big-endian length, data) off
/// the front of `pending` until one is the model id: group 3, code 1, 3 bytes.
/// RFCOMM keeps no message boundaries, and the battery message is as long as
/// the model id one, so neither chunks nor lengths can tell them apart.
fn take_model_id(pending: &mut Vec<u8>) -> Option<[u8; 3]> {
    while let [group, code, hi, lo, rest @ ..] = pending.as_slice() {
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        let data = rest.get(..len)?;
        let id = if (*group, *code) == (0x03, 0x01) { data.try_into().ok() } else { None };
        pending.drain(..4 + len);
        if id.is_some() {
            return id;
        }
    }
    None
}

/// Reads the Fast Pair message stream until the model id message arrives.
/// Nothing is written to this channel.
async fn read_model_id(mut reader: impl AsyncRead + Unpin) -> anyhow::Result<String> {
    let mut buf = [0u8; 256];
    let mut pending = Vec::new();
    tokio::time::timeout(MODEL_ID_TIMEOUT, async {
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                bail!("the Fast Pair channel closed before the model id arrived");
            }
            crate::debug!("fast pair rx {}", hex(&buf[..n]));
            pending.extend_from_slice(&buf[..n]);
            if let Some(id) = take_model_id(&mut pending) {
                return Ok(hex(&id).to_uppercase());
            }
        }
    })
    .await
    .map_err(|_| anyhow!("no model id on the Fast Pair channel within {}s", MODEL_ID_TIMEOUT.as_secs()))?
}

#[cfg(test)]
mod tests {
    use super::{read_model_id, take_model_id};

    // As sent by CMF Buds 2 (B197), with the address made up.
    const MODEL: &[u8] = &[0x03, 0x01, 0x00, 0x03, 0x3b, 0x13, 0x20];
    const ADDRESS: &[u8] = &[0x03, 0x02, 0x00, 0x06, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
    const BATTERY: &[u8] = &[0x03, 0x03, 0x00, 0x03, 0x64, 0x64, 0x7f];

    #[test]
    fn model_id_in_any_chunking() {
        let id = Some([0x3b, 0x13, 0x20]);
        assert_eq!(take_model_id(&mut MODEL.to_vec()), id);
        assert_eq!(take_model_id(&mut [MODEL, ADDRESS].concat()), id);
        assert_eq!(take_model_id(&mut [BATTERY, ADDRESS, MODEL].concat()), id);

        let mut pending = Vec::new();
        let found: Vec<_> = [BATTERY, MODEL]
            .concat()
            .iter()
            .filter_map(|b| {
                pending.push(*b);
                take_model_id(&mut pending)
            })
            .collect();
        assert_eq!(found, [[0x3b, 0x13, 0x20]]);
    }

    #[test]
    fn battery_is_not_a_model_id() {
        assert_eq!(take_model_id(&mut BATTERY.to_vec()), None);
    }

    #[tokio::test]
    async fn read_model_id_sharing_a_chunk() {
        let stream = [MODEL, ADDRESS].concat();
        assert_eq!(read_model_id(stream.as_slice()).await.unwrap(), "3B1320");
        assert!(read_model_id(BATTERY).await.is_err());
    }
}
