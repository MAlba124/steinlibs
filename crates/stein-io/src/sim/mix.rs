//! What a schedule is made of. Every number a hunter may want to turn is a [`Knob`] with a
//! default, set by name from `STEIN_SIM`. A seed and a mix give one [`Plan`].

use super::rng::Rng;

macro_rules! knobs {
    ($($name:ident = $default:expr,)*) => {
        /// Named as they are written in `STEIN_SIM`.
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Knob { $($name,)* }

        const KNOBS: &[(&str, Knob, u32)] = &[$((stringify!($name), Knob::$name, $default),)*];
    };
}

knobs! {
    // Weights of the backends and of the two programs.
    deferred = 35,
    coop = 20,
    plain = 10,
    epoll = 35,
    queue = 50,
    driver = 50,
    // Shape of a schedule.
    steps_min = 10,
    steps_max = 90,
    ops_min = 2,
    ops_max = 14,
    bufs_min = 2,
    bufs_max = 20,
    fds = 4,
    // The driver's queue slots, this many an op and some to spare. Its default is 2 and 16.
    per_op = 2,
    spare_min = 16,
    spare_max = 16,
    // Room of a socket's two buffers, at most.
    sock_room = 600,
    // What the kernel does, in a thousand.
    instant = 500,
    refuse = 200,
    punt = 300,
    short_io = 100,
    io_error = 20,
    eintr = 30,
    again = 15,
    // A completion queue of a few entries, which overflows where a real one takes a crowd.
    small_cq = 300,
    // A submission queue of a few entries, which is short of slots as one of more than 4096 is.
    small_sq = 200,
    // Readiness that comes between a request's try and its poll, which leaves it to task work.
    race = 60,
    // An enter that waits for nothing runs only the task work there was, 20 pieces at most.
    portion = 300,
    // Slots of the queue program near the end of their generations.
    aged = 50,
    // An open of an empty path, which the ring refuses as it takes the entry.
    bad_path = 40,
    // No memory for a new entry of an epoll set.
    no_watch = 15,
    late = 400,
    multi_end = 40,
    busy = 300,
    spurious = 40,
    drift = 250,
    // A worker's call that takes seconds, longer than a drain waits.
    wedge = 2,
    // A worker told to stop leaves the request to a poll all the same and the cancel is
    // lost, as before Linux 7.3.3.
    lost_stop = 300,
    // The program waits on the driver's descriptor in a loop of its own, not in a tick.
    embed = 300,
    // A receive or send on a socket that still connects, by the number `Io::op_fd` gives.
    early = 100,
    // The program takes a part of what is there.
    lazy = 300,
    // Memory pressure in the middle of a chain, which cuts it. Off, see SIM.md.
    cut_chain = 0,
    // A wrong byte on a stream, which no kernel gives. Shows that a failure is found.
    corrupt = 0,
    // The world moves inside a call too, before it looks at its descriptor.
    race_call = 0,
    // Pipes without `RWF_NOWAIT`, as before Linux 6.4.
    old_pipe = 0,
    // Queue program on epoll. A second operation on a side of a descriptor whose others
    // are all cancelled, or on any.
    follow = 0,
    crowd = 0,
    // Sockets that start unconnected, for `q_connect`.
    idle = 0,
    // Schedules that start with a watch table of a few numbers.
    small_watch = 0,
    // Polls for the end of the other side alone, and timers so short that a turn finds several.
    poll_end = 0,
    short_time = 0,
    // A close linked behind the operation it waits for, epoll too.
    chain_close = 0,
    // What the world does by itself while the program waits, in a thousand.
    world = 500,
    fin = 25,
    reset = 8,
    empty = 100,
    // Weights of the queue program's steps.
    q_nop = 10,
    q_recv = 60,
    q_recv_multi = 50,
    q_recv_all = 30,
    q_recv_from = 25,
    q_recv_msg = 30,
    q_send = 70,
    q_send_to = 20,
    q_send_msg = 20,
    q_accept = 20,
    q_accept_multi = 20,
    q_poll = 20,
    q_poll_multi = 15,
    q_read = 40,
    q_write = 40,
    q_read_stream = 20,
    q_statx = 10,
    q_append = 15,
    q_write_stream = 15,
    q_connect = 12,
    q_sockopt = 8,
    q_open = 20,
    q_path = 15,
    q_fsync = 10,
    q_splice = 10,
    q_timeout = 40,
    q_post = 10,
    q_close = 25,
    q_link = 90,
    q_apart = 15,
    q_cancel = 120,
    q_stale = 10,
    q_submit = 60,
    q_tick = 150,
    // A wait without a limit, while a timeout runs that must end it.
    q_wait = 25,
    q_reap = 150,
    q_provide = 60,
    q_group = 8,
    q_forget = 8,
    q_alarms = 10,
    q_world = 150,
    q_settle = 12,
    // Epoll only. The program waits on the queue's descriptor rather than in it, and
    // splices from a pipe.
    q_outside = 0,
    q_splice_pipe = 0,
    // Weights of the driver program's steps.
    d_recv = 50,
    d_recv_multi = 60,
    d_recv_into = 30,
    d_recv_from = 25,
    d_recv_msg = 25,
    d_send = 70,
    d_send_shared = 30,
    d_send_to = 15,
    d_send_msg = 15,
    d_accept = 20,
    d_accept_multi = 20,
    d_connect = 15,
    d_open = 25,
    d_stat_opened = 15,
    d_stat = 10,
    d_read = 30,
    d_read_into = 15,
    d_read_stream = 15,
    d_write = 30,
    d_read_mem = 20,
    d_write_mem = 20,
    d_path = 15,
    d_sync = 10,
    d_sockopt = 8,
    d_grow = 8,
    d_append = 15,
    d_splice = 10,
    d_ready = 15,
    d_timeout = 25,
    d_post = 12,
    d_stale_post = 5,
    d_crowd = 12,
    d_wake = 15,
    d_chain = 80,
    d_cancel = 70,
    d_stop = 60,
    d_close = 40,
    d_flush = 40,
    d_tick = 200,
    d_take = 200,
    d_release = 100,
    d_region = 15,
    d_world = 150,
    d_settle = 12,
    // A receive on a socket still connecting, and waits on the driver's descriptor.
    d_early = 0,
    d_outside = 0,
    // A second driver, that the first posts to. Off, so the plans of old seeds stay.
    d_far = 0,
    // A wake and a wait without limit for it. Off for the same reason.
    d_wait = 0,
    // At one, faults SIM.md lists as known fail a schedule as any other does. At zero the
    // programs stay clear of them.
    known = 0,
    // Schedules that leave out half the kinds of steps, crowd a few, and turn each fault of
    // the kernel off or up.
    swarm = 500,
    // Drivers with fewer queue slots than their operations can fill.
    tight = 200,
    // Ticks that wait longer than one epoll wait can.
    far = 5,
    // How a schedule ends, weights. All ops ended first, or a drop with ops in flight.
    end_quiet = 60,
    end_drop = 40,
}

/// One value a knob.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Mix {
    values: [u32; KNOBS.len()],
}

impl Mix {
    pub(super) fn new() -> Mix {
        Mix {
            values: core::array::from_fn(|index| KNOBS[index].2),
        }
    }

    pub(super) fn get(&self, knob: Knob) -> u32 {
        self.values[knob as usize]
    }

    /// Set a knob by name. A name with a trailing `*` sets every knob it begins, so
    /// `d_*=0 d_recv=1` leaves one kind of step. False for a name no knob has.
    pub(super) fn set(&mut self, name: &str, value: u32) -> bool {
        let mut found = false;
        for (index, (known, _, _)) in KNOBS.iter().enumerate() {
            let hit = match name.strip_suffix('*') {
                Some(prefix) => known.starts_with(prefix),
                None => *known == name,
            };
            if hit {
                self.values[index] = value;
                found = true;
            }
        }
        found
    }

    /// Leave out steps and change the moods, by the schedule's own choice.
    fn swarm(&mut self, rng: &mut Rng) {
        for (index, (name, knob, _)) in KNOBS.iter().enumerate() {
            let step = name.starts_with("q_") || name.starts_with("d_");
            if step && !NEEDED.contains(knob) {
                self.values[index] *= match rng.below(8) {
                    0..4 => 0,
                    4 => 8,
                    _ => 1,
                };
            }
        }
        for knob in MOODS {
            let value = &mut self.values[knob as usize];
            *value = match rng.below(4) {
                0 => 0,
                1 => (*value * 5).min(900),
                _ => *value,
            };
        }
    }

    /// The knobs that differ from their default, as `STEIN_SIM` takes them.
    pub(super) fn changed(&self) -> String {
        let mut text = String::new();
        for (index, (name, _, default)) in KNOBS.iter().enumerate() {
            if self.values[index] != *default {
                text.push_str(&format!(" {name}={}", self.values[index]));
            }
        }
        text
    }

    /// One of `knobs` by weight, `None` when all are zero.
    fn pick(&self, rng: &mut Rng, knobs: impl Iterator<Item = Knob> + Clone) -> Option<Knob> {
        let total = knobs.clone().map(|knob| self.get(knob)).sum();
        let mut at = rng.below(total);
        knobs.clone().find(|knob| {
            let weight = self.get(*knob);
            let hit = at < weight;
            at = at.saturating_sub(weight);
            hit
        })
    }
}

/// How the fake ring runs task work, or no ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Backing {
    Deferred,
    Coop,
    Plain,
    Epoll,
}

/// One call of the program. What the numbers mean is up to the kind, and they pick among
/// what is there, so a step still makes sense once others are dropped.
#[derive(Clone, Copy, Debug)]
pub(super) struct Step {
    pub(super) kind: Knob,
    pub(super) seed: u64,
}

/// A whole schedule.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub(super) seed: u64,
    pub(super) backing: Backing,
    pub(super) driver: bool,
    pub(super) quiet_end: bool,
    pub(super) ops: u32,
    pub(super) bufs: u32,
    pub(super) fds: u32,
    /// Fewer queue slots than the driver makes by default, zero for the default.
    pub(super) slots: u32,
    /// The mix of this schedule, see [`Knob::swarm`].
    pub(super) mix: Mix,
    pub(super) steps: Vec<Step>,
}

/// Faults and habits of the kernel and the world a swarm turns off or up.
const MOODS: [Knob; 21] = [
    Knob::portion,
    Knob::race,
    Knob::small_sq,
    Knob::instant,
    Knob::refuse,
    Knob::punt,
    Knob::short_io,
    Knob::io_error,
    Knob::eintr,
    Knob::again,
    Knob::small_cq,
    Knob::no_watch,
    Knob::late,
    Knob::multi_end,
    Knob::busy,
    Knob::spurious,
    Knob::lazy,
    Knob::world,
    Knob::fin,
    Knob::reset,
    Knob::empty,
];

/// Steps without which nothing gets anywhere.
const NEEDED: [Knob; 6] = [
    Knob::q_tick,
    Knob::q_reap,
    Knob::q_world,
    Knob::d_tick,
    Knob::d_take,
    Knob::d_world,
];

impl Plan {
    pub(super) fn new(seed: u64, mix: &Mix) -> Plan {
        let mut rng = Rng::new(seed);
        let backends = [Knob::deferred, Knob::coop, Knob::plain, Knob::epoll];
        let backing = match mix.pick(&mut rng, backends.into_iter()) {
            Some(Knob::coop) => Backing::Coop,
            Some(Knob::plain) => Backing::Plain,
            Some(Knob::epoll) => Backing::Epoll,
            _ => Backing::Deferred,
        };
        let program = mix.pick(&mut rng, [Knob::queue, Knob::driver].into_iter());
        let driver = program == Some(Knob::driver);
        let end = mix.pick(&mut rng, [Knob::end_quiet, Knob::end_drop].into_iter());
        let ops = rng.between(mix.get(Knob::ops_min), mix.get(Knob::ops_max));
        let bufs = rng.between(mix.get(Knob::bufs_min), mix.get(Knob::bufs_max));
        let count = rng.between(mix.get(Knob::steps_min), mix.get(Knob::steps_max));
        let prefix = if driver { "d_" } else { "q_" };
        let mut own = mix.clone();
        if rng.chance(mix.get(Knob::swarm)) {
            own.swarm(&mut rng);
        }
        let mix = &own;
        let kinds: Vec<Knob> = KNOBS
            .iter()
            .filter(|(name, _, _)| name.starts_with(prefix))
            .map(|(_, knob, _)| *knob)
            .collect();
        let steps = (0..count)
            .filter_map(|_| {
                let kind = mix.pick(&mut rng, kinds.iter().copied())?;
                Some(Step {
                    kind,
                    seed: rng.next(),
                })
            })
            .collect();
        Plan {
            seed,
            backing,
            driver,
            quiet_end: end != Some(Knob::end_drop),
            ops: ops.max(1),
            bufs: bufs.max(1),
            fds: mix.get(Knob::fds).max(1),
            slots: match rng.chance(mix.get(Knob::tight)) {
                true => rng.between(1, ops + 2),
                false => 0,
            },
            steps,
            mix: own,
        }
    }
}
