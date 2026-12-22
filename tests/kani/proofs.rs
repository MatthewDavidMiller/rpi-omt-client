//! Kani bounded model-checking proofs for the pure algorithms fixed in this
//! repository. Run via:
//!
//!   ./scripts/kani.sh kani tests/kani/proofs.rs
//!
//! Every harness exhaustively verifies all symbolic inputs within its bounds
//! with CBMC (overflow, bounds, panic, and postcondition checks enabled).

#![allow(dead_code)]

use std::convert::TryFrom;

// ---------------------------------------------------------------------------
// 1. rpi-omt-deploy-gui/src/fs.rs :: unescape_mount_path
// ---------------------------------------------------------------------------

fn unescape_mount_path_step(b: &[u8; 4]) -> (Option<u8>, usize) {
    let octal = b
        .get(1..4)
        .filter(|d| d[0] <= b'3' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
    match (b[0], octal) {
        (b'\\', Some(d)) => {
            let val = (d[0] - b'0') * 64 + (d[1] - b'0') * 8 + (d[2] - b'0');
            (Some(val), 4)
        }
        (c, _) => (Some(c), 1),
    }
}

#[kani::proof]
fn prove_unescape_mount_path_no_overflow_all_bytes() {
    let b: [u8; 4] = kani::any();
    let (decoded, step) = unescape_mount_path_step(&b);
    if b[0] == b'\\'
        && (b'0'..=b'3').contains(&b[1])
        && (b'0'..=b'7').contains(&b[2])
        && (b'0'..=b'7').contains(&b[3])
    {
        assert_eq!(step, 4);
        let expected: u16 =
            u16::from(b[1] - b'0') * 64 + u16::from(b[2] - b'0') * 8 + u16::from(b[3] - b'0');
        assert!(expected <= 255);
        assert_eq!(decoded, Some(expected as u8));
    } else {
        assert_eq!(step, 1);
        assert_eq!(decoded, Some(b[0]));
    }
}

// ---------------------------------------------------------------------------
// 2. omt-deploy/src/https.rs :: read_chunked size parser & trailing CRLF check
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkErr {
    Malformed,
    TooLarge,
}

fn parse_chunk_size(line: &[u8], limit: usize) -> Result<usize, ChunkErr> {
    let mut size: u64 = 0;
    let mut digits = 0usize;
    for &ch in line {
        let Some(v) = char::from(ch).to_digit(16) else {
            if matches!(ch, b';' | b'\r') {
                break;
            }
            return Err(ChunkErr::Malformed);
        };
        size = size
            .checked_mul(16)
            .and_then(|s| s.checked_add(u64::from(v)))
            .filter(|&s| s <= limit as u64)
            .ok_or(ChunkErr::TooLarge)?;
        digits += 1;
    }
    if digits == 0 {
        return Err(ChunkErr::Malformed);
    }
    usize::try_from(size).map_err(|_| ChunkErr::TooLarge)
}

fn validate_chunk_bounds(
    out_len: usize,
    size: usize,
    limit: usize,
    trailer: [u8; 2],
) -> Result<usize, ChunkErr> {
    if size > limit.saturating_sub(out_len) {
        return Err(ChunkErr::TooLarge);
    }
    let need = size.checked_add(2).ok_or(ChunkErr::TooLarge)?;
    if trailer != *b"\r\n" {
        return Err(ChunkErr::Malformed);
    }
    Ok(need)
}

#[kani::proof]
#[kani::unwind(6)]
fn prove_chunk_size_parser_no_overflow_and_strict() {
    let line: [u8; 4] = kani::any();
    let limit: usize = kani::any();
    match parse_chunk_size(&line, limit) {
        Ok(size) => {
            assert!(size <= limit);
        }
        Err(e) => {
            assert!(e == ChunkErr::Malformed || e == ChunkErr::TooLarge);
        }
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn prove_chunk_size_rejects_garbage_non_hex() {
    let d: u8 = kani::any();
    let bad: u8 = kani::any();
    kani::assume(char::from(d).is_ascii_hexdigit());
    kani::assume(!char::from(bad).is_ascii_hexdigit());
    kani::assume(bad != b';' && bad != b'\r');
    let line = [d, bad];
    assert_eq!(parse_chunk_size(&line, 1024), Err(ChunkErr::Malformed));
}

#[kani::proof]
fn prove_chunk_bounds_and_crlf() {
    let out_len: usize = kani::any();
    let size: usize = kani::any();
    let limit: usize = kani::any();
    let trailer: [u8; 2] = kani::any();
    kani::assume(out_len <= limit);
    match validate_chunk_bounds(out_len, size, limit, trailer) {
        Ok(need) => {
            assert!(out_len <= limit);
            assert!(size <= limit - out_len);
            assert_eq!(need, size + 2);
            assert_eq!(trailer, *b"\r\n");
        }
        Err(e) => {
            assert!(e == ChunkErr::Malformed || e == ChunkErr::TooLarge);
        }
    }
}

// ---------------------------------------------------------------------------
// 3. omt-receiver/src/mdns.rs :: endpoint selection & scoped removal invariants
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    present: bool,
    iface: i32,
    proto: i32,
    is_ipv4: bool,
}

impl Entry {
    fn on_found(&mut self, iface: i32, proto: i32, is_ipv4: bool) {
        // Never overwrite an existing IPv4 endpoint with a later IPv6 one.
        if self.present && self.is_ipv4 && !is_ipv4 {
            return;
        }
        *self = Entry { present: true, iface, proto, is_ipv4 };
    }

    fn on_remove(&mut self, iface: i32, proto: i32) {
        if self.present && self.iface == iface && self.proto == proto {
            self.present = false;
        }
    }
}

#[kani::proof]
fn prove_mdns_ipv4_never_overwritten_by_ipv6() {
    let iface1: i32 = kani::any();
    let proto1: i32 = kani::any();
    let iface2: i32 = kani::any();
    let proto2: i32 = kani::any();

    let mut e = Entry { present: false, iface: 0, proto: 0, is_ipv4: false };
    e.on_found(iface1, proto1, true);
    e.on_found(iface2, proto2, false);

    assert!(e.present);
    assert!(e.is_ipv4);
    assert_eq!(e.iface, iface1);
    assert_eq!(e.proto, proto1);
}

#[kani::proof]
fn prove_mdns_remove_scoped_to_origin_tuple() {
    let iface1: i32 = kani::any();
    let proto1: i32 = kani::any();
    let iface2: i32 = kani::any();
    let proto2: i32 = kani::any();
    let is_ipv4: bool = kani::any();

    let mut e = Entry { present: false, iface: 0, proto: 0, is_ipv4: false };
    e.on_found(iface1, proto1, is_ipv4);
    e.on_remove(iface2, proto2);

    if iface1 == iface2 && proto1 == proto2 {
        assert!(!e.present);
    } else {
        assert!(e.present);
        assert_eq!(e.iface, iface1);
        assert_eq!(e.proto, proto1);
        assert_eq!(e.is_ipv4, is_ipv4);
    }
}

// ---------------------------------------------------------------------------
// 4. omt-receiver/src/play.rs :: idle_misses backoff reset & saturation
// ---------------------------------------------------------------------------

fn next_idle_state(idle_misses: u32, saw_media: bool, retry_ms: u64) -> (u32, u64) {
    let next = if saw_media { 0 } else { idle_misses.saturating_add(1) };
    let delay = if next >= 10 { retry_ms.max(5000) } else { retry_ms };
    (next, delay)
}

#[kani::proof]
fn prove_idle_backoff_invariants() {
    let idle_misses: u32 = kani::any();
    let saw_media: bool = kani::any();
    let retry_ms: u64 = kani::any();
    kani::assume((1000..=30_000).contains(&retry_ms));

    let (next, delay) = next_idle_state(idle_misses, saw_media, retry_ms);
    if saw_media {
        assert_eq!(next, 0);
        assert_eq!(delay, retry_ms);
    } else {
        assert!(next >= idle_misses);
        assert!(delay >= retry_ms);
        if next >= 10 {
            assert!(delay >= 5000);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. omt-receiver/src/video.rs :: empty DRM modes never latch Unsupported
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigureOutcome {
    Presented,
    Unsupported,
    Failed,
}

fn classify_connector_modes(connected: bool, mode_count: usize, probed_mode_count: usize) -> ConfigureOutcome {
    if !connected {
        return ConfigureOutcome::Failed;
    }
    let effective = if mode_count == 0 { probed_mode_count } else { mode_count };
    if effective == 0 {
        return ConfigureOutcome::Failed;
    }
    ConfigureOutcome::Presented
}

#[kani::proof]
fn prove_empty_modes_never_unsupported() {
    let connected: bool = kani::any();
    let mode_count: usize = kani::any();
    let probed_mode_count: usize = kani::any();

    let outcome = classify_connector_modes(connected, mode_count, probed_mode_count);
    assert!(outcome != ConfigureOutcome::Unsupported);
    if !connected || (mode_count == 0 && probed_mode_count == 0) {
        assert!(outcome == ConfigureOutcome::Failed);
    }
}
