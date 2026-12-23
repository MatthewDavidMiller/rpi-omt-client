//! _omt._tcp browsing through the host's Avahi daemon over D-Bus, without
//! the Avahi client libraries. Only the two Avahi interfaces the browse
//! needs are called, every reply is re-validated against the shared target
//! grammar, and the whole browse -- method calls included -- is bounded by
//! the caller's deadline: a daemon that stops answering ends the browse on
//! the timer.

use omt_common::timefmt::now_ms;
use omt_protocol::{SOURCE_NAME_MAX_BYTES, is_valid_source_name};

use crate::dbus::{Arg, Bus, Message, SIGNAL};
use crate::discovery::{SourceSet, endpoint_from_parts};

const SERVICE: &str = "org.freedesktop.Avahi";
const SERVER_INTERFACE: &str = "org.freedesktop.Avahi.Server";
const BROWSER_INTERFACE: &str = "org.freedesktop.Avahi.ServiceBrowser";
const RESOLVER_INTERFACE: &str = "org.freedesktop.Avahi.ServiceResolver";
const SERVICE_TYPE: &str = "_omt._tcp";
/// AVAHI_IF_UNSPEC and AVAHI_PROTO_UNSPEC.
const UNSPEC: i32 = -1;
/// Cap on concurrently resolving services, bounding a flooded network.
const MAX_RESOLVERS: usize = 256;
/// Cap on remembered removals so a flapping network cannot grow the set.
const MAX_REMOVED: usize = 256;
/// How long `available` waits for the bus.
const AVAILABLE_TIMEOUT_MS: u64 = 2000;

pub(crate) fn available() -> bool {
    let deadline = now_ms() + AVAILABLE_TIMEOUT_MS;
    let Ok(mut bus) = Bus::open_system(deadline) else { return false };
    bus.call(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &[Arg::Str(SERVICE)],
        deadline,
    )
    .is_ok_and(|reply| {
        let mut r = reply.reader();
        reply.signature() == "b" && r.bool() && !r.failed
    })
}

fn is_signal(m: &Message, interface: &str, member: &str) -> bool {
    m.kind == SIGNAL && m.member() == Some(member) && m.interface() == Some(interface)
}

/// ItemNew and ItemRemove carry `iisssu`: interface, protocol, name, type,
/// domain, flags.
struct BrowserItem<'a> {
    interface: i32,
    protocol: i32,
    name: &'a str,
    kind: &'a str,
    domain: &'a str,
}

fn read_browser_item(m: &Message) -> Option<BrowserItem<'_>> {
    if m.signature() != "iisssu" {
        return None;
    }
    let mut r = m.reader();
    let item = BrowserItem {
        interface: r.i32(),
        protocol: r.i32(),
        name: r.string(),
        kind: r.string(),
        domain: r.string(),
    };
    let _ = r.u32();
    (!r.failed).then_some(item)
}

/// Found carries `iissssisqaayu`: the browser item's five leading fields,
/// then host, address protocol, address, port, the TXT records, and flags.
fn resolved_source(m: &Message) -> Option<(i32, i32, String, crate::channel::Endpoint)> {
    if m.signature() != "iissssisqaayu" {
        return None;
    }
    let mut r = m.reader();
    let interface = r.i32();
    let protocol = r.i32();
    let name = r.string();
    let _ = (r.string(), r.string(), r.string(), r.i32());
    let address = r.string();
    let port = r.u16();
    r.skip_aay();
    let _ = r.u32();
    if r.failed || r.pos != r.end || !is_valid_source_name(name) {
        return None;
    }
    Some((interface, protocol, name.to_owned(), endpoint_from_parts(address, port)?))
}

fn is_ipv4_endpoint(ep: &crate::channel::Endpoint) -> bool {
    ep.host.parse::<std::net::Ipv4Addr>().is_ok()
}

fn reply_path(reply: &Message) -> Option<String> {
    if reply.signature() != "o" {
        return None;
    }
    let mut r = reply.reader();
    let path = r.string();
    (!r.failed).then(|| path.to_owned())
}

pub(crate) fn browse(deadline_ms: u64, capacity: usize, out: &mut SourceSet) {
    out.items.clear();
    let Ok(mut bus) = Bus::open_system(deadline_ms) else { return };
    let browse_args =
        [Arg::I32(UNSPEC), Arg::I32(UNSPEC), Arg::Str(SERVICE_TYPE), Arg::Str(""), Arg::U32(0)];
    let Some(browser) = bus
        .call(
            Some(SERVICE),
            "/",
            Some(SERVER_INTERFACE),
            "ServiceBrowserNew",
            &browse_args,
            deadline_ms,
        )
        .ok()
        .and_then(|reply| reply_path(&reply))
    else {
        return;
    };
    let mut resolvers: Vec<((i32, i32, String), String)> = Vec::new();
    let mut seen: Vec<(i32, i32, String)> = Vec::new();
    let mut removed: Vec<(i32, i32, String)> = Vec::new();
    let mut origins: Vec<(String, i32, i32)> = Vec::new();
    // The timer fired, the bus closed, or a message failed to decode.
    while let Ok(m) = bus.next(deadline_ms) {
        if is_signal(&m, BROWSER_INTERFACE, "ItemNew") {
            if resolvers.len() < MAX_RESOLVERS
                && let Some(item) = read_browser_item(&m)
                && item.kind == SERVICE_TYPE
            {
                let key = (item.interface, item.protocol, item.name.to_owned());
                if let Some(pos) = removed.iter().position(|r| r == &key) {
                    removed.swap_remove(pos);
                }
                if seen.contains(&key) {
                    continue;
                }
                let args = [
                    Arg::I32(item.interface),
                    Arg::I32(item.protocol),
                    Arg::Str(item.name),
                    Arg::Str(item.kind),
                    Arg::Str(item.domain),
                    Arg::I32(UNSPEC),
                    Arg::U32(0),
                ];
                if let Some(path) = bus
                    .call(
                        Some(SERVICE),
                        "/",
                        Some(SERVER_INTERFACE),
                        "ServiceResolverNew",
                        &args,
                        deadline_ms,
                    )
                    .ok()
                    .and_then(|reply| reply_path(&reply))
                {
                    if item.name.len() <= SOURCE_NAME_MAX_BYTES && seen.len() < MAX_RESOLVERS {
                        seen.push(key.clone());
                    }
                    resolvers.push((key, path));
                }
            }
        } else if is_signal(&m, BROWSER_INTERFACE, "ItemRemove") {
            if let Some(item) = read_browser_item(&m) {
                let key = (item.interface, item.protocol, item.name.to_owned());
                if let Some(pos) = seen.iter().position(|s| s == &key) {
                    seen.swap_remove(pos);
                }
                if let Some(pos) = resolvers.iter().position(|(k, _)| k == &key) {
                    let (_, path) = resolvers.swap_remove(pos);
                    let _ =
                        bus.send_no_reply(SERVICE, &path, RESOLVER_INTERFACE, "Free", deadline_ms);
                }
                // Only remove the resolved entry if it came from the same
                // (interface, protocol) tuple so an IPv6 or secondary-NIC
                // expiry cannot wipe out a working IPv4 endpoint.
                if let Some(pos) = origins.iter().position(|(n, iface, proto)| {
                    n == item.name && *iface == item.interface && *proto == item.protocol
                }) {
                    origins.swap_remove(pos);
                    out.remove(item.name);
                }
                if removed.len() < MAX_REMOVED
                    && item.name.len() <= SOURCE_NAME_MAX_BYTES
                    && !removed.iter().any(|r| r == &key)
                {
                    removed.push(key);
                }
            }
        } else if is_signal(&m, RESOLVER_INTERFACE, "Found")
            && let Some((interface, protocol, name, endpoint)) = resolved_source(&m)
            && !removed.iter().any(|(i, p, n)| *i == interface && *p == protocol && n == &name)
            && (out.len() < capacity || out.items.iter().any(|s| s.name == name))
        {
            // Prefer IPv4 over IPv6 when both resolve for the same source name:
            // the appliance disables IPv6 SLAAC/RA, so an IPv6 announcement
            // arriving later must not overwrite a reachable IPv4 endpoint.
            let existing = out.items.iter().find(|s| s.name == name);
            if existing.is_some_and(|s| is_ipv4_endpoint(&s.endpoint))
                && !is_ipv4_endpoint(&endpoint)
            {
                continue;
            }
            if out.put(&name, &endpoint) {
                if let Some(entry) = origins.iter_mut().find(|(n, _, _)| n == &name) {
                    entry.1 = interface;
                    entry.2 = protocol;
                } else {
                    origins.push((name, interface, protocol));
                }
            }
        }
    }
    // Avahi keeps browser and resolver objects alive until freed. The frees
    // expect no reply, so teardown never waits on the daemon.
    let teardown = now_ms() + 500;
    for (_, path) in &resolvers {
        let _ = bus.send_no_reply(SERVICE, path, RESOLVER_INTERFACE, "Free", teardown);
    }
    let _ = bus.send_no_reply(SERVICE, &browser, BROWSER_INTERFACE, "Free", teardown);
}
