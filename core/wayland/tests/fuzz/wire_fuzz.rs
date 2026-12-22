//! Layer A: Raw Wayland binary wire codec and live transport fuzzer.
//!
//! Exercises:
//! 1. `peek_message`, `WireDecoder`, `WireEncoder`, `Fixed`, and incremental stream reassembly
//!    under arbitrary/mutated byte streams, random chunk boundaries, malformed headers/strings/
//!    arrays, and missing/excess `HostFd`s.
//! 2. Live `Compositor` + `DisplayBackend::accept` + `DisplayConnection` (`ClientTransport`) under
//!    concurrent rogue clients alongside a healthy `CanaryClient`.

use std::collections::VecDeque;
use std::sync::Arc;

use appine_kernel::display::{DisplayBackend, DisplayConnection, HostFd};
use appine_kernel::errno::Errno;
use appine_wayland::protocol::{
    GLOBALS, WL_DISPLAY_ID, wl_display, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use appine_wayland::wire::{
    Fixed, HEADER_SIZE, MAX_MESSAGE_SIZE, WireDecoder, WireEncoder, WireError, align4, peek_message,
};
use appine_wayland::{Compositor, OutputConfig};

use crate::harness::{
    CanaryClient, FuzzSink, make_fuzz_host_fd, open_fd_count, verify_teardown_and_fds, wl_msg,
};
use crate::prng::Rng;

/// Direct wire codec fuzzing (`peek_message`, `WireDecoder`, `WireEncoder`, `Fixed`).
pub fn fuzz_wire_codec(seed: u64, steps: usize) {
    let mut rng = Rng::new(seed ^ 0xA1A1_A1A1_1234_5678);

    // Boundary Fixed conversions must never panic.
    for v in [
        0.0,
        -0.0,
        1.0,
        -1.0,
        1e20,
        -1e20,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        let f = Fixed::from_f64(v);
        let _ = (f.to_f64(), f.to_i32_trunc(), f.raw());
    }
    for i in [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX - 1, i32::MAX] {
        let _ = Fixed::from_i32(i).to_i32_trunc();
    }

    for step in 0..steps {
        match rng.gen_usize(5) {
            0 => {
                // Arbitrary random bytes of various lengths including near MAX_MESSAGE_SIZE.
                let max_len = rng.pick(&[0, 7, 16, 128, 1024, MAX_MESSAGE_SIZE + 64]);
                let buf = rng.gen_bytes(max_len);
                if let Ok(Some(hdr)) = peek_message(&buf) {
                    assert!((HEADER_SIZE..=MAX_MESSAGE_SIZE).contains(&hdr.size));
                    assert_eq!(hdr.size % 4, 0);
                    assert!(hdr.size <= buf.len());
                    fuzz_decode_payload(&mut rng, &buf[HEADER_SIZE..hdr.size], false);
                }
            }
            1 => {
                // Crafted header with boundary sizes + random payload.
                let size_field = match rng.gen_usize(10) {
                    0 => 0,
                    1 => 4,
                    2 => 7,
                    3 => HEADER_SIZE,
                    4 => 10,
                    5 => 12,
                    6 => 64,
                    7 => MAX_MESSAGE_SIZE,
                    8 => MAX_MESSAGE_SIZE + 4,
                    _ => rng.next_u16() as usize,
                };
                let actual_len = match rng.gen_usize(3) {
                    0 => size_field.min(MAX_MESSAGE_SIZE + 16),
                    1 => size_field.saturating_sub(1).min(MAX_MESSAGE_SIZE + 16),
                    _ => rng.gen_usize(256),
                };
                let mut buf = vec![0u8; actual_len.max(HEADER_SIZE)];
                rng.fill_bytes(&mut buf);
                let (oid, op) = (rng.boundary_u32(), rng.next_u16());
                let word = ((size_field as u32) << 16) | (op as u32);
                buf[0..4].copy_from_slice(&oid.to_ne_bytes());
                buf[4..8].copy_from_slice(&word.to_ne_bytes());

                let res = peek_message(&buf);
                let wire_size = size_field & 0xffff;
                if !(HEADER_SIZE..=MAX_MESSAGE_SIZE).contains(&wire_size) {
                    assert!(matches!(res, Err(WireError::MalformedHeader { .. })));
                } else if !wire_size.is_multiple_of(4) {
                    assert!(matches!(res, Err(WireError::InvalidAlignment { .. })));
                } else if buf.len() < wire_size {
                    assert!(matches!(res, Ok(None)));
                } else {
                    let hdr = res.unwrap().unwrap();
                    assert_eq!((hdr.object_id, hdr.opcode), (oid, op));
                    fuzz_decode_payload(&mut rng, &buf[HEADER_SIZE..hdr.size], step % 16 == 0);
                }
            }
            2 => fuzz_roundtrip_and_mutate(&mut rng),
            3 => {
                // Adversarial string / array length headers (u32::MAX, non-NUL, invalid UTF-8).
                let bad_len = rng.pick(&[0u32, 1, 4, 16, 65_536, u32::MAX - 3, u32::MAX]);
                let mut payload = bad_len.to_ne_bytes().to_vec();
                let mut body = vec![0u8; align4(rng.gen_usize(32))];
                rng.fill_bytes(&mut body);
                if !body.is_empty() && rng.gen_bool() {
                    body[0] = 0xff;
                    *body.last_mut().unwrap() = 0xfe;
                }
                payload.extend_from_slice(&body);
                fuzz_decode_payload(&mut rng, &payload, false);
            }
            _ => fuzz_chunked_stream_reassembly(&mut rng),
        }
    }
}

fn fuzz_roundtrip_and_mutate(rng: &mut Rng) {
    let (oid, op) = (rng.boundary_u32(), rng.next_u16());
    let mut enc = WireEncoder::new(oid, op);
    let mut field_kinds = Vec::new();
    for _ in 0..rng.gen_usize(8) {
        let kind = rng.gen_usize(7);
        match kind {
            0 => {
                enc.u32(rng.boundary_u32());
            }
            1 => {
                enc.i32(rng.boundary_i32());
            }
            2 => {
                enc.fixed(Fixed(rng.boundary_i32()));
            }
            3 => {
                let s = rng.gen_string(64);
                enc.string(&s);
            }
            4 => {
                let s = rng.gen_bool().then(|| rng.gen_string(32));
                enc.opt_string(s.as_deref());
            }
            5 => {
                enc.array(&rng.gen_bytes(48));
            }
            _ => {
                let vals: Vec<u32> = (0..rng.gen_usize(12)).map(|_| rng.next_u32()).collect();
                enc.u32_array(&vals);
            }
        }
        field_kinds.push(kind);
    }
    let (mut bytes, _) = enc.finish();

    let hdr = peek_message(&bytes)
        .expect("valid encoded header")
        .expect("complete message");
    assert_eq!(
        (hdr.object_id, hdr.opcode, hdr.size),
        (oid, op, bytes.len())
    );
    let mut q = VecDeque::new();
    let mut dec = WireDecoder::new(&bytes[HEADER_SIZE..hdr.size], &mut q);
    for &kind in &field_kinds {
        match kind {
            0 => {
                dec.u32().unwrap();
            }
            1 => {
                dec.i32().unwrap();
            }
            2 => {
                dec.fixed().unwrap();
            }
            3 => {
                dec.string().unwrap();
            }
            4 => {
                dec.opt_string().unwrap();
            }
            5 | 6 => {
                dec.array().unwrap();
            }
            _ => unreachable!(),
        }
    }
    dec.finish().expect("roundtrip finish must succeed");

    rng.mutate_bytes(&mut bytes);
    if let Ok(Some(hdr)) = peek_message(&bytes) {
        fuzz_decode_payload(rng, &bytes[HEADER_SIZE..hdr.size], false);
    }
}

fn fuzz_chunked_stream_reassembly(rng: &mut Rng) {
    let mut stream = Vec::new();
    for _ in 0..(1 + rng.gen_usize(6)) {
        let mut enc = wl_msg!(rng.boundary_u32(), rng.next_u16(); u32(rng.next_u32()));
        if rng.gen_bool() {
            enc.string(&rng.gen_string(24));
        }
        let (mut m, _) = enc.finish();
        if rng.chance(1, 4) {
            rng.mutate_bytes(&mut m);
        }
        stream.extend_from_slice(&m);
    }

    let mut acc = Vec::new();
    let mut pos = 0;
    while pos < stream.len() {
        let chunk = (1 + rng.gen_usize(17)).min(stream.len() - pos);
        acc.extend_from_slice(&stream[pos..pos + chunk]);
        pos += chunk;
        for guard in 0..1024 {
            match peek_message(&acc) {
                Ok(Some(hdr)) => {
                    let msg: Vec<u8> = acc.drain(..hdr.size).collect();
                    fuzz_decode_payload(rng, &msg[HEADER_SIZE..], false);
                }
                Ok(None) => break,
                Err(_) => {
                    acc.clear();
                    break;
                }
            }
            assert!(guard < 1023, "peek_message loop made no progress");
        }
    }
}

fn fuzz_decode_payload(rng: &mut Rng, payload: &[u8], attach_fds: bool) {
    let mut fds = VecDeque::new();
    if attach_fds {
        for i in 0..rng.gen_usize(3) {
            fds.push_back(make_fuzz_host_fd(i));
        }
    }
    let mut dec = WireDecoder::new(payload, &mut fds);
    for _ in 0..(1 + rng.gen_usize(8)) {
        let _ = match rng.gen_usize(9) {
            0 => dec.u32().map(|_| ()),
            1 => dec.i32().map(|_| ()),
            2 => dec.fixed().map(|_| ()),
            3 => dec.object().map(|_| ()),
            4 => dec.new_id().map(|_| ()),
            5 => dec.opt_string().map(|_| ()),
            6 => dec.string().map(|_| ()),
            7 => dec.array().map(|_| ()),
            _ => dec.fd().map(|_| ()),
        };
    }
    let _ = dec.finish();
}

/// Live transport & raw wire fuzzing against a running `Compositor` with a parallel `CanaryClient`.
pub fn fuzz_live_transport(seed: u64, steps: usize) {
    let mut rng = Rng::new(seed ^ 0xB2B2_B2B2_8765_4321);
    let compositor = Compositor::new(OutputConfig::new(320, 240, 120), FuzzSink::new());
    let mut canary = CanaryClient::connect_and_map(&compositor, 320, 240);
    let baseline_fds = open_fd_count();

    let max_rogues = 4usize;
    let mut rogues: Vec<Arc<dyn DisplayConnection>> = (0..max_rogues)
        .map(|_| compositor.accept(1000, 1000, 100).unwrap())
        .collect();
    compositor.flush();

    let canary_interval = (steps / 6).clamp(16, 400);

    for step in 0..steps {
        if (rogues.is_empty() || (rogues.len() < max_rogues && rng.chance(1, 4)))
            && let Ok(conn) = compositor.accept(1000, 1000, 100 + (step as i32))
        {
            rogues.push(conn);
        }

        let idx = rng.gen_usize(rogues.len());
        let conn = Arc::clone(&rogues[idx]);

        match rng.gen_usize(12) {
            0..=2 => {
                // Arbitrary random bytes, possibly fragmented across multiple chunks.
                let total_len = match rng.gen_usize(4) {
                    0 => 1 + rng.gen_usize(12),
                    1 => 8 + rng.gen_usize(128),
                    2 => 256 + rng.gen_usize(2048),
                    _ => rng.gen_usize(64),
                };
                let bytes = rng.gen_bytes(total_len);
                let _ = send_chunked(&mut rng, &conn, &bytes, Vec::new());
            }
            3 | 4 => {
                // Semi-valid / mutated Wayland header + payload + optional mismatched HostFd.
                let (mut bytes, fds) = build_adversarial_wire_message(&mut rng);
                if rng.chance(1, 2) {
                    rng.mutate_bytes(&mut bytes);
                }
                let _ = send_chunked(&mut rng, &conn, &bytes, fds);
            }
            5 => {
                // Huge wl_registry.bind interface string (tests error string truncation).
                let reg_id = 2 + (rng.next_u32() % 6);
                let _ = send_enc_chunked(
                    &mut rng,
                    &conn,
                    wl_msg!(WL_DISPLAY_ID, wl_display::REQ_GET_REGISTRY; u32(reg_id)),
                );
                let bad_iface = "A".repeat(MAX_MESSAGE_SIZE - 40);
                let _ = send_enc_chunked(
                    &mut rng,
                    &conn,
                    wl_msg!(reg_id, wl_registry::REQ_BIND; u32(GLOBALS[0].name as u32), string(&bad_iface), u32(1), u32(reg_id + 100)),
                );
            }
            6 => {
                // Excess HostFds attached to a 0-fd request (tests rx_fds leak/cap).
                let (bytes, _) = wl_msg!(WL_DISPLAY_ID, wl_display::REQ_SYNC; u32(2 + (rng.next_u32() % 10_000))).finish();
                let fds = (0..(1 + rng.gen_usize(6)))
                    .map(|i| make_fuzz_host_fd(i + step))
                    .collect();
                let _ = send_chunked(&mut rng, &conn, &bytes, fds);
            }
            7 => {
                // Stalled-reader s2c flooding: bind seat & spam get_keyboard without recv().
                let _ = send_enc_chunked(
                    &mut rng,
                    &conn,
                    wl_msg!(WL_DISPLAY_ID, wl_display::REQ_GET_REGISTRY; u32(2)),
                );
                let _ = send_enc_chunked(
                    &mut rng,
                    &conn,
                    wl_msg!(2, wl_registry::REQ_BIND; u32(5), string("wl_seat"), u32(8), u32(3)),
                );
                for k in 0..(4 + rng.gen_usize(12)) {
                    if send_enc_chunked(
                        &mut rng,
                        &conn,
                        wl_msg!(3, wl_seat::REQ_GET_KEYBOARD; u32(100 + k as u32)),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
            8 => {
                // Edge-case recv(max_bytes, max_fds), readiness, unread, wake_gen.
                let _ = (
                    conn.readiness(),
                    conn.unread(),
                    conn.wake_gen(),
                    conn.drain_wake(),
                );
                let (max_b, max_f) =
                    rng.pick(&[(0, 0), (0, 4), (1, 0), (4, 0), (16, 1), (65536, 16)]);
                let closed = match conn.recv(max_b, max_f) {
                    Ok(m) => m.data.is_empty() && m.fds.is_empty() && (max_b > 0 || max_f > 0),
                    Err(Errno::ECONNRESET) => true,
                    _ => false,
                };
                if closed {
                    conn.close();
                    rogues.remove(idx);
                }
            }
            9 => {
                if rng.gen_bool() {
                    conn.shutdown_dir(rng.gen_bool(), true);
                } else {
                    conn.close();
                    rogues.remove(idx);
                }
            }
            10 => {
                compositor.flush();
                let _ = compositor.snapshot().render_rgba();
                compositor.on_vsync(step as u32);
            }
            _ => {
                compositor.flush();
                for _ in 0..4 {
                    match conn.recv(4096, 8) {
                        Ok(m) if !m.data.is_empty() || !m.fds.is_empty() => {}
                        Err(Errno::EAGAIN) => break,
                        _ => {
                            conn.close();
                            rogues.remove(idx);
                            break;
                        }
                    }
                }
            }
        }

        if step % canary_interval == 0 {
            compositor.flush();
            canary.verify_healthy((step / canary_interval) as u8, 1000 + step as u32);
        }
    }

    compositor.flush();
    canary.verify_healthy(0xEE, 99_999);

    for conn in rogues.drain(..) {
        conn.close();
    }
    canary.close();
    compositor.flush();
    verify_teardown_and_fds(&compositor, baseline_fds, "Layer A fuzzing");
}

fn send_enc_chunked(
    rng: &mut Rng,
    conn: &Arc<dyn DisplayConnection>,
    enc: WireEncoder,
) -> Result<(), Errno> {
    let (bytes, fds) = enc.finish();
    send_chunked(rng, conn, &bytes, fds)
}

fn send_chunked(
    rng: &mut Rng,
    conn: &Arc<dyn DisplayConnection>,
    bytes: &[u8],
    mut fds: Vec<HostFd>,
) -> Result<(), Errno> {
    let mut off = 0;
    let mut first = true;
    while off < bytes.len() || (first && !fds.is_empty()) {
        let rem = bytes.len() - off;
        let chunk_len = if rem == 0 {
            0
        } else {
            match rng.gen_usize(5) {
                0 => 1,
                1 => 3.min(rem),
                2 => 7.min(rem),
                3 => (1 + rng.gen_usize(32)).min(rem),
                _ => rem,
            }
        };
        let mut chunk_fds = if first {
            first = false;
            std::mem::take(&mut fds)
        } else {
            Vec::new()
        };
        match conn.send(&bytes[off..off + chunk_len], &mut chunk_fds) {
            Ok(n) => {
                off += n;
                if n == 0 && chunk_fds.is_empty() && rem == 0 {
                    break;
                }
            }
            Err(Errno::EAGAIN) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn build_adversarial_wire_message(rng: &mut Rng) -> (Vec<u8>, Vec<HostFd>) {
    match rng.gen_usize(6) {
        0 => wl_msg!(WL_DISPLAY_ID, wl_display::REQ_SYNC; u32(rng.boundary_u32())).finish(),
        1 => wl_msg!(WL_DISPLAY_ID, wl_display::REQ_GET_REGISTRY; u32(rng.boundary_u32())).finish(),
        2 => wl_msg!(
            rng.boundary_u32(), wl_shm::REQ_CREATE_POOL;
            u32(rng.boundary_u32()), i32(rng.boundary_i32()), fd(make_fuzz_host_fd(rng.gen_usize(6))),
        )
        .finish(),
        3 => wl_msg!(
            rng.boundary_u32(), wl_shm_pool::REQ_CREATE_BUFFER;
            u32(rng.boundary_u32()), i32(rng.boundary_i32()), i32(rng.boundary_i32()),
            i32(rng.boundary_i32()), i32(rng.boundary_i32()), u32(rng.boundary_u32()),
        )
        .finish(),
        4 => {
            let mut enc = WireEncoder::new(rng.boundary_u32(), rng.next_u16());
            for _ in 0..rng.gen_usize(6) {
                enc.u32(rng.boundary_u32());
            }
            if rng.chance(1, 3) {
                enc.fd(make_fuzz_host_fd(rng.gen_usize(6)));
            }
            enc.finish()
        }
        _ => {
            let g = rng.choose(GLOBALS).unwrap();
            let iface = if rng.gen_bool() {
                g.interface.to_owned()
            } else {
                rng.gen_string(128)
            };
            let name = if rng.gen_bool() {
                g.name as u32
            } else {
                rng.boundary_u32()
            };
            let ver = if rng.gen_bool() {
                1 + (rng.next_u32() % g.version)
            } else {
                rng.boundary_u32()
            };
            wl_msg!(2, wl_registry::REQ_BIND; u32(name), string(&iface), u32(ver), u32(rng.boundary_u32()))
                .finish()
        }
    }
}
