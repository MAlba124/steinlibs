//! A ring peer that a chained post names stays open until the post ran, as a linked
//! `MSG_RING` looks its descriptor up only when it starts.

use super::*;

fn ring() -> Option<Io> {
    let io = Io::with_backend(Storage::new(8, 8), 64, Backend::Uring).ok()?;
    (io.backend() == Backend::Uring).then_some(io)
}

/// Ticks `io` until `done` holds or the limit passes.
fn tick_until(io: &mut Io, done: impl Fn(&mut Io) -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < LIMIT {
        if done(io) {
            return true;
        }
        io.tick(Some(Duration::from_millis(5))).expect("tick");
    }
    false
}

#[test]
fn a_ring_peer_closed_behind_a_chained_post_stays_until_the_post_ran() {
    let (Some(mut io), Some(mut target)) = (ring(), ring()) else {
        return;
    };
    let peer = io.peer(target.mailbox().expect("mailbox"));
    let (gate_r, gate_w) = io.pipe().expect("gate");
    io.chain();
    let head = io.ready(gate_r, false).expect("ready");
    io.post(peer, 7).expect("post");
    io.flush().expect("flush");
    assert!(io.close(peer.fd()));
    assert_eq!(
        io.parked.len(),
        1,
        "the peer closed while a chained post names it"
    );

    let gate = io.fd(gate_w).expect("gate");
    rustix::io::write(gate, b"go").expect("open the gate");
    let head_done = |io: &mut Io| {
        while let Some(c) = io.next_completion() {
            if c.op == head {
                return true;
            }
        }
        false
    };
    assert!(tick_until(&mut io, head_done), "the head never ran");
    assert!(
        tick_until(&mut io, |io| io.parked.is_empty()),
        "the peer never closed"
    );
    let posted = |io: &mut Io| {
        while let Some(c) = io.next_completion() {
            if c.kind == Kind::Msg {
                return c.op.to_user_data() == 7;
            }
        }
        false
    };
    assert!(
        tick_until(&mut target, posted),
        "the post never reached its peer"
    );
}
