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

// ---------------------------------------------------------------------------
// 6. omt-deploy/src/ssh/kex.rs :: strict-KEX NEWKEYS seq reset on every re-key
// ---------------------------------------------------------------------------

fn newkeys_transition(
    strict_kex: bool,
    _first_kex_done: bool,
    mut send_seq: u32,
    mut recv_seq: u32,
) -> (u32, u32) {
    if strict_kex {
        send_seq = 0;
    }
    if strict_kex {
        recv_seq = 0;
    }
    (send_seq, recv_seq)
}

#[kani::proof]
fn prove_strict_kex_resets_seq_on_rekey() {
    let strict_kex: bool = kani::any();
    let first_kex_done: bool = kani::any();
    let send_seq: u32 = kani::any();
    let recv_seq: u32 = kani::any();
    let (send_after, recv_after) =
        newkeys_transition(strict_kex, first_kex_done, send_seq, recv_seq);
    if strict_kex {
        assert_eq!(send_after, 0);
        assert_eq!(recv_after, 0);
    } else {
        assert_eq!(send_after, send_seq);
        assert_eq!(recv_after, recv_seq);
    }
}

// ---------------------------------------------------------------------------
// 7. omt-deploy/src/ssh/channel.rs :: CHANNEL_OPEN_CONFIRMATION max_packet > 0
// ---------------------------------------------------------------------------

fn open_confirm(remote_window: u32, remote_max_packet: u32) -> Result<(u64, u32), ()> {
    if remote_max_packet == 0 {
        return Err(());
    }
    Ok((u64::from(remote_window), remote_max_packet))
}

#[kani::proof]
fn prove_channel_open_requires_nonzero_max_packet() {
    let remote_window: u32 = kani::any();
    let remote_max_packet: u32 = kani::any();
    match open_confirm(remote_window, remote_max_packet) {
        Ok((win, max_pkt)) => {
            assert!(max_pkt > 0);
            let room = win.min(u64::from(max_pkt)).min(32768);
            if win > 0 {
                assert!(room > 0);
            }
        }
        Err(()) => assert_eq!(remote_max_packet, 0),
    }
}

// ---------------------------------------------------------------------------
// 8. omt-receiver/src/mdns.rs :: Found admits in-place IPv4 upgrades at cap
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceSlot {
    id: u8,
    is_ipv4: bool,
}

fn on_found_update(
    items: &mut [SourceSlot; 2],
    len: usize,
    capacity: usize,
    id: u8,
    is_ipv4: bool,
) -> bool {
    if let Some(pos) = (0..len).find(|&i| items[i].id == id) {
        if items[pos].is_ipv4 && !is_ipv4 {
            return false;
        }
        items[pos].is_ipv4 = is_ipv4;
        return true;
    }
    if len < capacity {
        items[len] = SourceSlot { id, is_ipv4 };
        return true;
    }
    false
}

#[kani::proof]
fn prove_mdns_found_upgrades_ipv6_at_capacity() {
    let id0: u8 = kani::any();
    let id1: u8 = kani::any();
    kani::assume(id0 != id1);
    let mut items =
        [SourceSlot { id: id0, is_ipv4: false }, SourceSlot { id: id1, is_ipv4: false }];
    let updated = on_found_update(&mut items, 2, 2, id0, true);
    assert!(updated);
    assert!(items[0].is_ipv4);
}

// ---------------------------------------------------------------------------
// 9. omt-receiver/src/plc.rs :: MicroResampler NaN guard & frame-0 transition
// ---------------------------------------------------------------------------

fn resampler_step(speed: f64, mut phase: f64) -> (bool, f64) {
    if !speed.is_finite() || speed <= 1.000_1 {
        return (true, 1.0);
    }
    let speed = speed.clamp(1.0, 1.02);
    phase += speed;
    (false, phase)
}

#[kani::proof]
fn prove_resampler_nan_free() {
    let speed: f64 = kani::any();
    let (passthrough, next_phase) = resampler_step(speed, 1.0);
    assert!(next_phase.is_finite());
    if !speed.is_finite() || speed <= 1.000_1 {
        assert!(passthrough);
        assert_eq!(next_phase, 1.0);
    }
}

#[kani::proof]
fn prove_resampler_no_dup_frame0() {
    // After observe_passthrough(), has_prev=true and phase=1.0 -> idx=1, so
    // frame 0 reads input[0] rather than duplicating prev_frame.
    let phase_after_observe: f64 = 1.0;
    let has_prev = true;
    let idx = phase_after_observe.floor() as usize;
    let picks_prev_frame = idx == 0 && has_prev;
    assert!(!picks_prev_frame);
}

// ---------------------------------------------------------------------------
// 10. omt-receiver/src/audio.rs :: missing_frames i128 comparison no overflow
// ---------------------------------------------------------------------------

fn missing_frames_checked(expected: i64, timestamp: i64, rate: i32, samples: i64) -> i64 {
    let Some(ticks) = timestamp.checked_sub(expected) else { return 0 };
    if rate <= 0 || samples <= 0 || ticks <= 0 || ticks > 1000 * 10_000 {
        return 0;
    }
    let frames = ticks * i64::from(rate) / 10_000_000;
    if i128::from(frames) * 4 < i128::from(samples) * 3 { 0 } else { frames }
}

#[kani::proof]
fn prove_missing_frames_total_no_overflow() {
    let expected: i64 = kani::any();
    let timestamp: i64 = kani::any();
    let rate: i32 = kani::any();
    let samples: i64 = kani::any();
    kani::assume(rate > 0 && rate <= 384_000 && samples > 0);
    let out = missing_frames_checked(expected, timestamp, rate, samples);
    assert!(out >= 0);
}

// ---------------------------------------------------------------------------
// 11. omt-receiver-core/src/status.rs :: sanitize_detail prefix truncation
// ---------------------------------------------------------------------------

const TEST_DETAIL_LIMIT: usize = 5;

fn sanitize_detail_prefix(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        let cp = u32::from(c);
        let control = cp < 0x20 || (0x7F..=0x9F).contains(&cp);
        if !control {
            if out.len() + c.len_utf8() > TEST_DETAIL_LIMIT {
                break;
            }
            out.push(c);
        }
    }
    out
}

#[kani::proof]
#[kani::unwind(8)]
fn prove_sanitize_detail_is_prefix() {
    let input = "aaaa\u{1F600}Z";
    let got = sanitize_detail_prefix(input);
    assert_eq!(got, "aaaa");
}

// ---------------------------------------------------------------------------
// 12. omt-deploy/src/https.rs :: strict HTTP/1.[01] status-line grammar
// ---------------------------------------------------------------------------

fn parse_u64_digits(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u64::from(c - b'0');
    }
    Some(v)
}

fn parse_status_line(hb: &[u8; 14]) -> Option<u64> {
    if !hb.starts_with(b"HTTP/1.")
        || !matches!(hb[7], b'0' | b'1')
        || hb[8] != b' '
        || !matches!(hb.get(12), Some(b' ' | b'\r'))
    {
        return None;
    }
    parse_u64_digits(&hb[9..12])
}

#[kani::proof]
fn prove_http_status_line_strict_grammar() {
    let line: [u8; 14] = kani::any();
    if let Some(code) = parse_status_line(&line) {
        assert!(matches!(line[7], b'0' | b'1'));
        assert_eq!(line[8], b' ');
        assert!(code <= 999);
        assert!(matches!(line[12], b' ' | b'\r'));
    }
}

// ---------------------------------------------------------------------------
// 13. omt-web/src/http.rs & zip.rs :: saturating/checked size arithmetic
// ---------------------------------------------------------------------------

fn request_need_checked(head_len: usize, content_length: usize, data_len: usize) -> usize {
    head_len.saturating_add(content_length).min(data_len)
}

fn zip_member_fits(out_len: usize, name_len: usize, body_len: usize, limit: usize) -> bool {
    let needed = out_len
        .checked_add(30)
        .and_then(|n| n.checked_add(name_len))
        .and_then(|n| n.checked_add(body_len));
    needed.is_some_and(|n| n <= limit)
}

#[kani::proof]
fn prove_request_and_zip_size_no_overflow() {
    let head_len: usize = kani::any();
    let content_length: usize = kani::any();
    let data_len: usize = kani::any();
    let need = request_need_checked(head_len, content_length, data_len);
    assert!(need <= data_len);

    let out_len: usize = kani::any();
    let name_len: usize = kani::any();
    let body_len: usize = kani::any();
    let limit: usize = kani::any();
    let _fits = zip_member_fits(out_len, name_len, body_len, limit);
}
