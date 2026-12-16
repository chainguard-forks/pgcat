//! Memory a client can make `read_message()` allocate.
//!
//! The message length is client-controlled. Range-checking it against
//! `MAX_MESSAGE_LEN` is not enough on its own: if `read_message()` sizes its
//! buffer from the declared length, a client can declare 1 GiB - 2, send no
//! body, and pin about 1 GiB per connection. Memory must grow with the bytes
//! that actually arrive.
//!
//! This is an integration test so that it gets its own binary, where a
//! tracking global allocator can record the largest single allocation each
//! thread requests. `#[tokio::test]` runs on the current thread, so the
//! allocations `read_message()` makes are attributed to the test's thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use bytes::BufMut;
use pgcat::errors::Error;
use pgcat::messages::{read_message, MAX_MESSAGE_LEN};
use tokio::io::AsyncWriteExt;

struct TrackLargest;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    // try_with: the thread-local may already be gone during thread teardown.
    let _ = LARGEST.try_with(|l| {
        if size > l.get() {
            l.set(size)
        }
    });
}

unsafe impl GlobalAlloc for TrackLargest {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOC: TrackLargest = TrackLargest;

fn reset_largest() {
    LARGEST.with(|l| l.set(0));
}

fn largest() -> usize {
    LARGEST.with(|l| l.get())
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// One code byte, a big-endian i32 length (which counts its own 4 bytes),
/// then `body`.
fn framed(code: u8, len: i32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.put_u8(code);
    out.put_i32(len);
    out.extend_from_slice(body);
    out
}

#[tokio::test]
async fn read_message_memory_follows_bytes_received_not_declared_length() {
    struct Case {
        name: &'static str,
        declared_len: i32,
        /// Body bytes the client sends before closing the connection.
        body_sent: usize,
        want_ok: bool,
        /// Upper bound on the largest single allocation during the read.
        max_alloc: usize,
    }

    // Before any body arrives, read_message() may hold at most 64 KiB.
    let cases = [
        Case {
            name: "declares MAX_MESSAGE_LEN, sends no body",
            declared_len: MAX_MESSAGE_LEN,
            body_sent: 0,
            want_ok: false,
            max_alloc: 64 * KIB,
        },
        Case {
            name: "declares 256 MiB, sends no body",
            declared_len: 256 * MIB as i32,
            body_sent: 0,
            want_ok: false,
            max_alloc: 64 * KIB,
        },
        Case {
            name: "declares MAX_MESSAGE_LEN, sends 100 KiB then closes",
            declared_len: MAX_MESSAGE_LEN,
            body_sent: 100 * KIB,
            want_ok: false,
            // The buffer may double as it grows, so allow twice what was sent.
            max_alloc: 2 * (100 * KIB + 5),
        },
        // A complete message never needs a buffer larger than itself, even
        // when its size is just past a power of two.
        Case {
            name: "declares and sends a 4 MiB body",
            declared_len: 4 * MIB as i32 + 4,
            body_sent: 4 * MIB,
            want_ok: true,
            max_alloc: 4 * MIB + 5,
        },
        Case {
            name: "declares and sends a 100 KiB body",
            declared_len: 100 * KIB as i32 + 4,
            body_sent: 100 * KIB,
            want_ok: true,
            max_alloc: 100 * KIB + 5,
        },
        Case {
            name: "declares and sends an empty body",
            declared_len: 4,
            body_sent: 0,
            want_ok: true,
            max_alloc: MIB,
        },
    ];

    for c in cases {
        let body: Vec<u8> = (0..c.body_sent).map(|i| (i % 251) as u8).collect();
        let wire = framed(b'Q', c.declared_len, &body);

        let (mut client, mut server) = tokio::io::duplex(64 * KIB);
        let writer = tokio::spawn(async move {
            // The reader may stop early on an error; a failed write is fine.
            let _ = client.write_all(&wire).await;
            // Dropping the client closes the stream, so a short body ends in EOF.
        });

        reset_largest();
        let result = read_message(&mut server).await;
        let got_largest = largest();
        writer.await.unwrap();

        match (&result, c.want_ok) {
            (Ok(msg), true) => assert_eq!(
                &msg[..],
                &framed(b'Q', c.declared_len, &body)[..],
                "{}: message bytes differ",
                c.name
            ),
            (Err(Error::SocketError(_)), false) => {}
            _ => panic!(
                "{}: want_ok={} got {:?} (declared_len={}, body_sent={})",
                c.name,
                c.want_ok,
                result.as_ref().map(|m| m.len()),
                c.declared_len,
                c.body_sent
            ),
        }
        assert!(
            got_largest <= c.max_alloc,
            "{}: largest allocation {} bytes exceeds {} (declared_len={}, body_sent={})",
            c.name,
            got_largest,
            c.max_alloc,
            c.declared_len,
            c.body_sent
        );
    }
}
