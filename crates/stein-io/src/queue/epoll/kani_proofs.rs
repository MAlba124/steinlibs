use super::*;

static mut NOW: Duration = Duration::ZERO;
static mut WAITS: u32 = 0;

const NO_EVENT: Result<(usize, bool), Errno> = Ok((0, false));

fn passed() -> Duration {
    // SAFETY: Kani runs one thread.
    unsafe { NOW }
}

fn clock() -> Instant {
    // SAFETY: on Linux seconds and nanoseconds, for which zero is a value.
    let boot: Instant = unsafe { core::mem::zeroed() };
    boot + passed()
}

/// `epoll_wait(2)`, which without an event returns once `timeout` has passed and not before.
/// An event, the timer or a signal may end it at any point.
fn waits_or_wakes(
    _poll: &Poll,
    timeout: Option<Duration>,
    _out: &mut [Event; EVENTS],
) -> Result<(usize, bool), Errno> {
    let Some(timeout) = timeout else {
        assert!(false);
        return NO_EVENT;
    };
    // What every kernel this backend serves takes in one call.
    assert!(timeout <= LONGEST);
    let late: u32 = kani::any();
    kani::assume(late < 1_000_000_000);
    // SAFETY: as above.
    unsafe {
        WAITS += 1;
        NOW += timeout + Duration::new(0, late);
    }
    match kani::any::<u8>() {
        0 => Ok((1, false)),
        1 => Ok((0, true)),
        2 => Err(Errno::INTR),
        _ => NO_EVENT,
    }
}

/// Waits of up to three rounds, the rounds of a longer one do the same.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Instant::now, clock)]
#[kani::stub(Poll::wait_once, waits_or_wakes)]
fn epoll_a_long_wait_ends_no_sooner_than_asked() {
    let poll = core::mem::ManuallyDrop::new(Poll::unreal());
    let (secs, nanos): (u32, u32) = (kani::any(), kani::any());
    kani::assume(nanos < 1_000_000_000);
    let asked = Duration::new(u64::from(secs), nanos);
    kani::assume(asked <= LONGEST * 3);
    let mut out = [Event::EMPTY; EVENTS];
    let got = poll.wait(Some(asked), &mut out);

    assert!(got != NO_EVENT || passed() >= asked);
    // SAFETY: as above.
    let waits = unsafe { WAITS };
    assert!(waits >= 1 && waits <= 3);
    kani::cover!(got == NO_EVENT && waits == 3, "three rounds");
    kani::cover!(
        got == NO_EVENT && waits == 1 && asked == LONGEST,
        "one full round"
    );
    kani::cover!(
        got == Ok((0, true)) && waits == 2,
        "the timer ends the second round"
    );
}
