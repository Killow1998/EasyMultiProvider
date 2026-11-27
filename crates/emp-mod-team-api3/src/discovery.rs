use emp_modules::team_host::DiscoveredWorkspace;
use emp_transport::lan_datagram;
use serde::Deserialize;
use std::{io, net::Ipv4Addr, time::Duration};

const PORT: u16 = 43219;
const QUERY: &[u8] = b"EMP-team-origin-v1";
const DISCOVERY_WINDOW: Duration = Duration::from_millis(900);

#[derive(Deserialize)]
struct Announcement {
    base: String,
    workspace: String,
}

fn local_networks() -> io::Result<Vec<(Ipv4Addr, Ipv4Addr)>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(addr)
                if addr.ip.is_private()
                    && addr.broadcast.is_some()
                    && matches!(
                        interface.oper_status,
                        if_addrs::IfOperStatus::Up | if_addrs::IfOperStatus::Unknown
                    ) =>
            {
                Some((addr.ip, addr.netmask))
            }
            _ => None,
        })
        .collect())
}

use crate::{
    protocol::workspace_origin,
    workspace::{Client, Failure, failure},
};
use serde_json::{Value, json};

impl Client {
    pub(super) fn discover(&self) -> Result<Value, Failure> {
        let networks = local_networks().map_err(network_error)?;
        let found = self
            .runtime
            .block_on(lan_datagram::broadcast(
                PORT,
                QUERY,
                &networks,
                DISCOVERY_WINDOW,
                |bytes| serde_json::from_slice::<Announcement>(bytes).ok(),
            ))
            .map_err(network_error)?;
        Ok(json!({"workspaces":workspaces(found)}))
    }

    pub(super) fn announce(&self, origin: &str, reply: &Value) -> Result<(), Failure> {
        let mut announcement = self.announcement.lock().expect("Team announcement");
        if announcement
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return Ok(());
        }
        let active = reply["expires_in"]
            .as_u64()
            .ok_or_else(|| failure(400, "invalid_workspace_request"))?;
        let socket = lan_datagram::AnnouncementSocket::bind(PORT).map_err(network_error)?;
        let networks = local_networks().map_err(network_error)?;
        let response = json!({"base":origin,"workspace":reply["workspace"]}).to_string();
        *announcement = Some(
            socket
                .announce(
                    &self.runtime,
                    networks,
                    QUERY,
                    response.into_bytes(),
                    Duration::from_secs(active),
                )
                .map_err(network_error)?,
        );
        Ok(())
    }

    pub(super) fn stop_discovery(&self) {
        if let Some(task) = self.announcement.lock().expect("Team announcement").take() {
            task.abort();
        }
    }
}

fn workspaces(found: Vec<Announcement>) -> Vec<DiscoveredWorkspace> {
    let mut workspaces = std::collections::BTreeMap::new();
    for item in found {
        if let Ok(origin) = workspace_origin(&item.base)
            && origin.scheme() == "https"
        {
            workspaces.insert(origin.to_string(), item.workspace);
        }
    }
    workspaces
        .into_iter()
        .map(|(base, name)| DiscoveredWorkspace { base, name })
        .collect()
}

fn network_error(_: io::Error) -> Failure {
    failure(503, "workspace_discovery_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_keeps_only_normalized_https_origins_and_latest_name() {
        let found = [
            ("HTTPS://Z.example", "earlier"),
            ("z.example/", "latest"),
            ("http://127.0.0.1:23", "loopback"),
            ("https://a.example", "first"),
            ("https://a.example/path", "path"),
            ("https://user@a.example", "credentials"),
        ]
        .map(|(base, workspace)| Announcement {
            base: base.into(),
            workspace: workspace.into(),
        });
        assert_eq!(
            json!(workspaces(Vec::from(found))),
            json!([
                {"base":"https://a.example/","name":"first"},
                {"base":"https://z.example/","name":"latest"}
            ])
        );
    }
}
