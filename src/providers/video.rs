//! A video backend as a provider (`kind = "video"`, or the implicit `video`): `desk provider
//! test` runs its programs, `desk provider endpoints` lists the cameras. Devices reach it through
//! a script binding's `video = { … }`, never as `provider = …` (see `crate::video`).

use std::time::Duration;

use async_trait::async_trait;

use super::{Endpoint, EndpointUse, Provider, ProviderInfo};
use crate::error::Result;
use crate::model::Capability;
use crate::video::Backend;

pub struct VideoProvider(pub Backend);

#[async_trait]
impl Provider for VideoProvider {
    async fn test(&self) -> Result<ProviderInfo> {
        let (v4l2, ffmpeg) = self.0.versions().await?;
        let cameras = self.0.cameras().await?;
        let n = match cameras.len() {
            1 => "1 camera".to_string(),
            n => format!("{n} cameras"),
        };
        Ok(ProviderInfo {
            detail: format!("{v4l2}; {ffmpeg}; {n}"),
        })
    }

    /// Every camera (a node that captures video), with the key that picks it: its USB serial
    /// number when no other camera has the same, else its USB port (`usb_path`), else the node.
    async fn endpoints(&self, _capability: Capability) -> Result<Vec<Endpoint>> {
        let cameras = self.0.cameras().await?;
        let serial_unique = |s: &str| {
            cameras
                .iter()
                .filter(|c| c.node.serial_number.as_deref() == Some(s))
                .count()
                == 1
        };
        Ok(cameras
            .iter()
            .map(|c| {
                let n = &c.node;
                let mut params = toml::Table::new();
                match (&n.serial_number, &n.usb_path) {
                    (Some(s), _) if serial_unique(s) => {
                        params.insert("serial_number".into(), toml::Value::String(s.clone()));
                    }
                    (_, Some(p)) => {
                        params.insert("usb_path".into(), toml::Value::String(p.clone()));
                    }
                    _ => {
                        params.insert("device".into(), toml::Value::String(n.node.clone()));
                    }
                }
                Endpoint {
                    id: n.node.clone(),
                    name: Some(format!(
                        "{} ({}, bus {})",
                        c.card,
                        crate::video::describe_node(n),
                        c.bus_info
                    )),
                    state: None,
                    params,
                }
            })
            .collect())
    }

    /// As a script binding's `video = { … }`, never as `provider = …`.
    fn endpoint_use(&self) -> EndpointUse {
        let id = &self.0.id;
        let backend = if self.0.implicit {
            String::new()
        } else {
            format!(", and `backend = \"{id}\"`")
        };
        EndpointUse::Connection {
            key: "video",
            not_native: "a video backend is reached through a model's `video = { … }` binding \
                         (a script binding with `video = { usb_vid = …, usb_pid = … }`), not \
                         `provider = …`",
            note: format!(
                "(a model gives `usb_vid` and `usb_pid`; which unit goes in your desk.toml: \
                 `serial_number`, `usb_path` (the USB port) or `device`{backend}. /dev/videoN \
                 numbers change between boots)"
            ),
            none_found: format!(
                "video backend `{id}` found no cameras (is one plugged in, and may this user \
                 open /dev/video*? the `video` group)"
            ),
        }
    }

    /// `test` and `endpoints` run several queries, each under the backend's own `timeout`.
    fn query_ceiling(&self) -> Duration {
        Duration::from_secs(120)
    }

    /// The implicit backend is listed only on Linux with `v4l2-ctl` on PATH.
    fn present(&self) -> bool {
        crate::video::supported() && self.0.v4l2_ctl.found
    }
}
