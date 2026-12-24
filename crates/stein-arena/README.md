# stein-arena

Allocators over one reserved anonymous mapping each. A reservation takes address space
only, pages are committed on first write. The mapping never moves and never grows, so a
full reservation is an `ArenaError::Full`, not a reallocation.

- `Bump`: allocates from `&self` and hands out `&mut` slices that live until `Bump::reset`,
  which needs `&mut self`. The pick for per-frame or per-call scratch, and the backend for
  `Vec<T, &Bump>`.
- `Arena`: allocates from `&mut self` and hands out `Span` offsets instead of references,
  for bytes that are stored once and looked up later.
- `Grow`: a list of `Copy` values that grows in place inside its own reservation, so a
  pointer into it stays valid while it grows.
- `Chunks`: equal chunks handed out in runs and taken back in any order, with idle ones
  returned to the kernel on request. The backing for pools whose size classes share memory.
- `Text`: UTF-8 text on a `Grow`, checked once when it is committed.
- `Interner`: strings in, dense `u32` ids out, each distinct string stored once.

```rust
use stein_arena::Bump;

let mut bump = Bump::reserve(1 << 20).expect("reserve 1 MiB of address space");
let squares = bump.alloc_slice(4, 0u32).expect("room");
for (index, square) in squares.iter_mut().enumerate() {
    *square = (index * index) as u32;
}
let name = bump.copy_str("frame").expect("room");
assert_eq!(squares, &[0, 1, 4, 9]);
assert_eq!(name, "frame");
bump.reset();
assert!(bump.is_empty());
```

`&Bump` implements `Allocator`. A collection's growth stays in place while its block is
the newest, and dropping the newest block gives its bytes back.

```rust
use stein_arena::Bump;

let bump = Bump::reserve(1 << 20).expect("reserve 1 MiB of address space");
{
    let mut samples: Vec<f32, &Bump> = Vec::new_in(&bump);
    samples.extend_from_slice(&[0.25, 0.5]);
    samples.push(1.0);
    assert_eq!(samples, [0.25, 0.5, 1.0]);
}
assert!(bump.is_empty());
```

Unix only, through `mmap` and `madvise`. Tested on 64-bit and 32-bit Linux. Other Unix
targets such as Android, macOS and the BSDs are meant to work but are not tested here.
Windows, WASI, Redox, Hurd and the console targets fail to build with a message saying so. Under `vm.overcommit_memory=2` reservations count against the commit limit.

The minimum supported Rust version is 1.100.

Licensed under the MIT license, see `LICENSE`.
