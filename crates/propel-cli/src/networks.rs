//! `propel-engine network create|ls|inspect|rm`: clients of the daemon's `/v1/networks` routes
//! (docs/api-v1.md#network-groups). `--json` prints the daemon's answer as it is.

use crate::cli::NetworkCmd;
use crate::client::{Client, seg};
use crate::instances::short_id;
use crate::ui::{self, Cell, Paint, Style};
use crate::{Out, emit_json, line};
use propel_core::Result;
use propel_proto::api::{CreateNetworkRequest, Network, NetworkMember, NetworkMemberSpec, NetworkRole};
use std::io::Write;

fn role(r: NetworkRole) -> &'static str {
    match r {
        NetworkRole::Proxy => "proxy",
        NetworkRole::Backend => "backend",
    }
}

/// `lobby → 172.16.1.1:25565` for a backend, the role for a proxy.
fn reached_as(m: &NetworkMember) -> String {
    match (&m.service, &m.address) {
        (Some(s), Some(a)) => format!("{s} → {a}"),
        _ => role(m.role).to_owned(),
    }
}

fn slot(m: &NetworkMember) -> String {
    m.slot.map_or_else(|| "–".to_owned(), |n| format!("slot {n}"))
}

/// The `create` request from the command line: proxies first, then backends in order (their
/// order is their addresses').
pub fn request(name: &str, proxies: &[String], backends: &[(String, String)]) -> CreateNetworkRequest {
    let proxy = proxies.iter().map(|i| NetworkMemberSpec {
        instance: i.clone(),
        role: NetworkRole::Proxy,
        service: None,
    });
    let backend = backends.iter().map(|(svc, i)| NetworkMemberSpec {
        instance: i.clone(),
        role: NetworkRole::Backend,
        service: Some(svc.clone()),
    });
    CreateNetworkRequest {
        name: name.to_owned(),
        members: proxy.chain(backend).collect(),
    }
}

/// The network table: name, proxies, backends (`service → address`), and the id with `verbose`.
pub fn ls_lines(v: &[Network], s: Style, verbose: bool) -> Vec<String> {
    if v.is_empty() {
        return vec![format!(
            "No networks. {} makes one.",
            s.accent("propel-engine network create NAME --proxy INSTANCE --backend SERVICE=INSTANCE")
        )];
    }
    let rows: Vec<Vec<Cell>> = v
        .iter()
        .map(|n| {
            let of = |r: NetworkRole| -> Vec<&NetworkMember> {
                n.members.iter().filter(|m| m.role == r).collect()
            };
            let proxies = of(NetworkRole::Proxy)
                .iter()
                .map(|m| short_id(&m.instance).to_owned())
                .collect::<Vec<_>>()
                .join(", ");
            let backends = of(NetworkRole::Backend)
                .iter()
                .map(|m| reached_as(m))
                .collect::<Vec<_>>()
                .join(", ");
            let mut r = Vec::new();
            if verbose {
                r.push(Cell::new(&n.id, Paint::Dim));
            }
            r.push(Cell::new(&n.name, Paint::Strong));
            r.push(Cell::plain(proxies));
            r.push(Cell::plain(backends));
            r
        })
        .collect();
    let header: &[&str] = if verbose {
        &["ID", "NAME", "PROXIES", "BACKENDS"]
    } else {
        &["NAME", "PROXIES", "BACKENDS"]
    };
    ui::table(s, header, &rows)
}

/// One network, member by member.
pub fn inspect_lines(n: &Network, s: Style) -> Vec<String> {
    let mut out = vec![
        format!("{} {}", s.strong(&n.name), s.dim(&n.id)),
        format!("  created  {}", n.created_at),
    ];
    for m in &n.members {
        out.push(format!(
            "  {:<8} {}  {}  {}",
            role(m.role),
            m.instance,
            reached_as(m),
            slot(m)
        ));
    }
    out
}

pub fn run(c: &Client, cmd: &NetworkCmd, o: Out, out: &mut dyn Write) -> Result<()> {
    let s = o.style();
    match cmd {
        NetworkCmd::Create { name, proxy, backend } => {
            let n: Network = c.call("POST", "/v1/networks", Some(&request(name, proxy, backend)))?;
            if o.json {
                return emit_json(out, &n);
            }
            if o.quiet {
                return line(out, &n.id);
            }
            line(
                out,
                format!("{} Created network {}", s.ok("✓"), s.strong(&n.name)),
            )?;
            for m in n.members.iter().filter(|m| m.role == NetworkRole::Backend) {
                line(out, format!("  {}  {}", reached_as(m), s.dim(&m.instance)))?;
            }
            Ok(())
        }
        NetworkCmd::Ls => {
            let v: Vec<Network> = c.get("/v1/networks")?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return v.iter().try_for_each(|n| line(out, &n.id));
            }
            ls_lines(&v, s, o.verbose > 0)
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        NetworkCmd::Inspect { network } => {
            let n: Network = c.get(&format!("/v1/networks/{}", seg(network)))?;
            if o.json {
                return emit_json(out, &n);
            }
            inspect_lines(&n, s).into_iter().try_for_each(|l| line(out, l))
        }
        NetworkCmd::Rm { network } => {
            let n: Network = c.call::<(), _>("DELETE", &format!("/v1/networks/{}", seg(network)), None)?;
            if o.json {
                return emit_json(out, &n);
            }
            if o.quiet {
                return Ok(());
            }
            line(
                out,
                format!("{} Removed network {}", s.ok("✓"), s.strong(&n.name)),
            )
        }
    }
}
