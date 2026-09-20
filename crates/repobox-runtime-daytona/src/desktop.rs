//! The noVNC desktop, over Daytona's `computer_use` and a **probed** port.
//!
//! The desktop is not the supervisor's. `modal_neura_start.sh` contains no
//! Xvfb, x11vnc, noVNC or xfce at all; the base image carries all four, and
//! Daytona drives them itself through `computer_use`, which manages `xvfb`,
//! `xfce4`, `x11vnc` and `novnc` as four auto-restarting processes.
//!
//! Two rules govern everything here, and both exist because their absence
//! produces a failure nobody can diagnose from the outside:
//!
//! 1. **Never sign a URL for a port that is not listening.** A signed preview
//!    URL for a dead port does not 404 — it hangs or 502s behind an opaque
//!    hostname, which reads as a broken sandbox rather than as a desktop that
//!    was never started.
//! 2. **A default is not a probe result.** `6080` is what websockify listens
//!    on in our image, measured on 2026-09-20 — but it is reported as
//!    [`DesktopPortSource::Default`] when that is how it was chosen, so a
//!    reader can always tell which rung answered.
//!
//! The entry path is `/vnc.html`, not `/`. Measured: the preview root serves
//! websockify's own directory listing of the noVNC install tree, which is both
//! useless and a small information leak.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_hosted::record::HostedRecord;

use crate::{DaytonaRuntime, sandbox_id_of, sidecar};

/// The path that actually serves noVNC, and the query it accepts.
///
/// `autoconnect=1` skips the connect button; `resize=remote` asks the server
/// to match the browser window rather than scaling a fixed framebuffer. Both
/// verified against the image's own noVNC on 2026-09-20.
pub const NOVNC_PATH: &str = "/vnc.html?autoconnect=1&resize=remote";

/// Which rung of the ladder produced the noVNC port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopPortSource {
    /// websockify's own startup line, and the port is listening.
    Logs,
    /// A listening socket whose process is `websockify` or `novnc`.
    Probe,
    /// `6080`, chosen only because `ss` showed something listening on it.
    Default,
}

impl DesktopPortSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Probe => "probe",
            Self::Default => "default",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "logs" => Some(Self::Logs),
            "probe" => Some(Self::Probe),
            "default" => Some(Self::Default),
            _ => None,
        }
    }
}

/// What `computer_use` was asked to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopAction {
    Start,
    Status,
    Stop,
}

impl DesktopAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Status => "status",
            Self::Stop => "stop",
        }
    }
}

/// A desktop that answered, with the port it was **observed** on.
#[derive(Clone, Debug)]
pub struct Desktop {
    /// `active` or `inactive`, `computer_use`'s own word.
    pub status: String,
    /// `None` after a `stop`, and after a `status` on a desktop that is not
    /// running. A `Some` here always means "listening", never "expected".
    pub novnc_port: Option<u16>,
    pub novnc_port_source: Option<DesktopPortSource>,
    /// Measured 5901, not 5900: the managed `x11vnc` runs `-rfbport 5901` and
    /// 5900 exists only as an IPv6 bind, so anything hardcoding 5900 over IPv4
    /// fails to connect.
    pub vnc_port: Option<u16>,
    pub display: Option<String>,
    pub listening_ports: Vec<u16>,
}

impl Desktop {
    pub fn is_active(&self) -> bool {
        self.status.eq_ignore_ascii_case("active")
    }

    /// The noVNC port, or the refusal that names why there is not one.
    ///
    /// Separate from the field so that every caller about to *sign* a URL goes
    /// through one check rather than each deciding for itself what a missing
    /// port means.
    pub fn require_novnc_port(&self, sandbox_name: &str) -> Result<u16> {
        self.novnc_port.ok_or_else(|| {
            StackErrorCode::HostedDesktopPortUnknown.error(format!(
                "the desktop on Daytona sandbox `{sandbox_name}` reports `{}` but nothing is listening on a noVNC port; the ports observed listening were {}. No URL was signed, because a signed preview URL for a port nothing answers on fails in a browser with no diagnosis",
                self.status,
                if self.listening_ports.is_empty() {
                    "none".to_owned()
                } else {
                    self.listening_ports
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ))
        })
    }
}

impl DaytonaRuntime {
    /// Drive `computer_use` and probe for the port it is really serving on.
    pub async fn desktop(&self, record: &HostedRecord, action: DesktopAction) -> Result<Desktop> {
        let Some(sandbox_id) = sandbox_id_of(record) else {
            return Err(StackErrorCode::HostedDesktopUnavailable.error(format!(
                "the launch record for `{}` names no sandbox, so there is no desktop to reach",
                record.sandbox_name
            )));
        };
        let response = self
            .invoke(
                "desktop",
                &serde_json::json!({
                    "sandbox_id": sandbox_id,
                    "action": action.as_str(),
                }),
            )
            .await?;
        let data = sidecar::payload(&response);
        let status = data
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        if status == "unavailable" {
            let reason = data
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("the reason was not reported");
            return Err(StackErrorCode::HostedDesktopUnavailable.error(format!(
                "Daytona's computer_use surface could not {} the desktop on sandbox `{}`: {reason}",
                action.as_str(),
                record.sandbox_name
            )));
        }
        Ok(Desktop {
            status: status.to_owned(),
            novnc_port: read_port(data, "novnc_port"),
            novnc_port_source: data
                .get("desktop_port_source")
                .and_then(serde_json::Value::as_str)
                .and_then(DesktopPortSource::from_token),
            vnc_port: read_port(data, "vnc_port"),
            display: data
                .get("display")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            listening_ports: data
                .get("listening_ports")
                .and_then(serde_json::Value::as_array)
                .map(|ports| {
                    ports
                        .iter()
                        .filter_map(|port| {
                            u16::try_from(port.as_u64().unwrap_or(0))
                                .ok()
                                .filter(|port| *port != 0)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

fn read_port(data: &serde_json::Value, name: &str) -> Option<u16> {
    u16::try_from(data.get(name)?.as_u64()?)
        .ok()
        .filter(|port| *port != 0)
}

/// The URL an operator opens, given a signed origin for the noVNC port.
///
/// The path is load-bearing: the preview root serves websockify's directory
/// listing of the noVNC install tree, so a caller handed the bare origin sees
/// a file index and concludes the desktop is broken.
pub fn novnc_url(signed_origin: &str) -> String {
    format!("{}{NOVNC_PATH}", signed_origin.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop(port: Option<u16>, listening: &[u16]) -> Desktop {
        Desktop {
            status: "active".to_owned(),
            novnc_port: port,
            novnc_port_source: port.map(|_| DesktopPortSource::Probe),
            vnc_port: Some(5901),
            display: Some(":0".to_owned()),
            listening_ports: listening.to_vec(),
        }
    }

    /// The rule PR9 exists for: nothing listening means a refusal, never 6080
    /// on faith.
    #[test]
    fn nothing_listening_refuses_instead_of_assuming_the_default_port() {
        let error = desktop(None, &[2280, 22222])
            .require_novnc_port("rbx-1")
            .expect_err("a refusal");
        assert_eq!(error.code, "hosted_desktop_port_unknown");
        assert!(
            error.message.contains("2280, 22222"),
            "the refusal names what WAS listening: {}",
            error.message
        );
        assert!(
            !error.message.contains("6080"),
            "it must not suggest the default as though it had been observed: {}",
            error.message
        );
        assert_eq!(
            desktop(Some(6080), &[6080])
                .require_novnc_port("rbx-1")
                .unwrap(),
            6080
        );
    }

    /// A default and a probe result are different claims, and the source token
    /// is how a reader tells them apart.
    #[test]
    fn every_rung_of_the_ladder_round_trips_its_own_name() {
        for source in [
            DesktopPortSource::Logs,
            DesktopPortSource::Probe,
            DesktopPortSource::Default,
        ] {
            assert_eq!(DesktopPortSource::from_token(source.as_str()), Some(source));
        }
        assert_eq!(DesktopPortSource::from_token("guess"), None);
        assert_ne!(DesktopPortSource::Default, DesktopPortSource::Probe);
    }

    /// The bare preview root is websockify's directory listing, so the path is
    /// part of the deliverable and not decoration.
    #[test]
    fn the_desktop_url_carries_the_vnc_html_entry_path() {
        assert_eq!(
            novnc_url("https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/"),
            "https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/vnc.html?autoconnect=1&resize=remote"
        );
    }
}
