# stein-core

Identity and storage primitives for the stein stack. `no_std`, no dependencies, never
allocates. Every container is a fixed-capacity view over storage the caller supplies,
so memory use is decided once, up front, and a full container refuses rather than grows.

- `handle::Pool` and `handle::Handle`: a generational slot pool. A handle is a slot index
  plus a generation, so a handle to a removed value never resolves to the value that
  reused its slot.
- `buf::BlockPool` and `buf::BlockId`: a pool of equal byte blocks with read and write
  cursors, for receive and transmit buffers. Ids are generational like handles.
- `keyed::KeyedStore`: state keyed by a caller hash and pruned by the frame it was last
  touched on, for immediate mode UI widgets.

```rust
use stein_core::handle::Pool;

let mut slots: [Option<u32>; 4] = [const { None }; 4];
let mut generations = [0u32; 4];
let mut free = [0u32; 4];
let mut pool = Pool::new(&mut slots, &mut generations, &mut free)
    .expect("storage lengths agree");

let seven = pool.insert(7).expect("capacity 4");
assert_eq!(pool.get(seven), Some(&7));
assert_eq!(pool.remove(seven), Some(7));
assert_eq!(pool.get(seven), None);
```

The minimum supported Rust version is 1.100.

Licensed under the MIT license, see `LICENSE`.
