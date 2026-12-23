# WASIX memory mappings

The engine implements `mmap`, `munmap`, `mprotect`, `msync` and `madvise`
as WASIX syscalls. A libc calls them directly; it no longer needs to
emulate them with `malloc`. The mappings stay correct across `fork`:
`MAP_SHARED` memory is the same memory in the parent and the child, and
`MAP_PRIVATE` memory is copied.

## Imports

All five are in the modules `wasix_32v1` and `wasix_64v1`. `ptr` and
`size` are `u32` in `wasix_32v1` and `u64` in `wasix_64v1`. Every
function returns an `errno` (`u16`, as other WASIX syscalls do).

| Name       | Parameters                                                                            |
|------------|---------------------------------------------------------------------------------------|
| `mmap`     | `addr: ptr, len: size, prot: u32, flags: u32, fd: u32, offset: u64, ret_addr: *ptr`   |
| `munmap`   | `addr: ptr, len: size`                                                                |
| `mprotect` | `addr: ptr, len: size, prot: u32`                                                     |
| `msync`    | `addr: ptr, len: size, flags: u32`                                                    |
| `madvise`  | `addr: ptr, len: size, advice: u32`                                                   |

`mmap` writes the address of the mapping to `ret_addr`.

## Constants

These are the Linux generic values, which wasix-libc already uses.

| Name                  | Value      |
|-----------------------|------------|
| `PROT_READ`           | `0x1`      |
| `PROT_WRITE`          | `0x2`      |
| `PROT_EXEC`           | `0x4`      |
| `MAP_SHARED`          | `0x01`     |
| `MAP_PRIVATE`         | `0x02`     |
| `MAP_SHARED_VALIDATE` | `0x03`     |
| `MAP_FIXED`           | `0x10`     |
| `MAP_ANONYMOUS`       | `0x20`     |
| `MAP_NORESERVE`       | `0x4000`   |
| `MAP_POPULATE`        | `0x8000`   |
| `MAP_FIXED_NOREPLACE` | `0x100000` |
| `MS_ASYNC`            | `1`        |
| `MS_INVALIDATE`       | `2`        |
| `MS_SYNC`             | `4`        |
| `MADV_NORMAL`         | `0`        |
| `MADV_RANDOM`         | `1`        |
| `MADV_SEQUENTIAL`     | `2`        |
| `MADV_WILLNEED`       | `3`        |
| `MADV_DONTNEED`       | `4`        |
| `MADV_FREE`           | `8`        |
| `MADV_DONTFORK`       | `10`       |
| `MADV_DOFORK`         | `11`       |
| `MADV_HUGEPAGE`       | `14`       |
| `MADV_NOHUGEPAGE`     | `15`       |

## Pages

The mapping unit is the wasm page, 64 KiB. Lengths are rounded up to
whole pages. Addresses given with `MAP_FIXED`, `MAP_FIXED_NOREPLACE`,
`munmap`, `mprotect`, `msync` and `madvise` must be multiples of 64 KiB.
`getpagesize()` and `sysconf(_SC_PAGESIZE)` should return 65536 so that
programs that align by hand get the same answer.

## mmap

* Without `MAP_ANONYMOUS`, `fd` and `offset` name a file; see
  [File mappings](#file-mappings).
* `MAP_SHARED` (or `MAP_SHARED_VALIDATE`) maps a new host memory object
  over the range. After `fork`, the child maps the same object at the
  same address, so a write in either process is seen by the other. A
  futex word in that range (`pthread_mutex_t` or `sem_t` with
  `pshared = 1`) wakes waiters in both processes.
* `MAP_PRIVATE` gives zeroed memory that belongs to this process. After
  `fork`, the child has a copy.
* Without `MAP_FIXED`, `addr` is a hint and is ignored. The engine first
  reuses a range that an earlier `mmap` grew and a `munmap` freed. If no
  freed range is large enough, it grows the memory by `len` and maps the
  new end.
* `MAP_FIXED` replaces whatever is at `addr .. addr + len`. The range
  must lie inside the current memory. It may cover memory that the libc
  allocator owns; that memory then becomes the new mapping, as on Linux.
* `MAP_FIXED_NOREPLACE` returns `EEXIST` if any page of the range is
  already an `mmap` mapping.
* `MAP_NORESERVE` and `MAP_POPULATE` are accepted and change nothing.
  With `MAP_SHARED_VALIDATE`, any other unknown flag returns `ENOTSUP`.
* `prot` is recorded but not enforced. Every page stays readable and
  writable, and `PROT_NONE` guard pages do not trap.

Errors:

| Errno     | When                                                                  |
|-----------|-----------------------------------------------------------------------|
| `EINVAL`  | `len` is 0, unknown `prot` bits, no mapping type, unaligned fixed `addr` |
| `ENODEV`  | `fd` is not a file, or a shared writable mapping of a file of a package |
| `EBADF`   | no such `fd`                                                          |
| `EACCES`  | `fd` not readable, or not writable for a shared writable mapping      |
| `ENOTSUP` | unknown flag with `MAP_SHARED_VALIDATE`, or the host cannot map objects |
| `ENOMEM`  | the memory cannot grow, or a fixed range ends beyond the memory       |
| `EEXIST`  | `MAP_FIXED_NOREPLACE` over a mapping                                  |
| `EOVERFLOW` | the address does not fit `ptr`                                      |

## File mappings

`offset` must be a multiple of 64 KiB (`EINVAL` otherwise).

* **Host files** (a mapped directory or volume) are mapped themselves.
  With `MAP_SHARED`, writes reach the file and other mappings of it, and
  a fork child maps the same file. With `MAP_PRIVATE`, writes stay in the
  process and a fork child gets a copy. A shared mapping of a descriptor
  opened read-only is readable only. The mapping may reach past the end of
  the file: a private one reads as zero there; in a shared one the pages
  that the file does not reach fault (4 KiB pages on most hosts).
* **A file that shrinks under a mapping.** Pages past the new end of the
  file fault. Wasm code that touches one traps, which ends that process
  only. A syscall that reads or writes one (a `write` from such a buffer,
  a `read` into it) fails with `EFAULT`. The engine itself never crashes
  on it.
* **Files in the engine's memory** (`/tmp` and `/dev/shm` without a volume)
  behave the same. The first mapping moves the bytes of the file into an
  object of the host that has no name, and `read`, `write`, `ftruncate` and
  every mapping act on it from then on. So `shm_open` is an `open` of
  `/dev/shm/<name>`: programs of one run share it, another run has a
  `/dev/shm` of its own. The object never gets shorter: where the file is cut
  under a mapping, the pages behind its end read as zero and do not fault.
* **Files of packages and of overlay layers** are copied when they are
  mapped. `MAP_PRIVATE` and `MAP_SHARED` without `PROT_WRITE` work. Later
  writes to the file are not seen through the mapping, and a shared mapping
  cannot be made writable with `mprotect` (`EACCES`). `MAP_SHARED` with
  `PROT_WRITE` returns `ENODEV`.
* A futex word in a file (`sem_open`, a mutex with `pshared = 1`) belongs to
  the file: programs that opened it apart wake each other.
* `msync` writes shared host file mappings back; `MS_SYNC` waits.
* Hosts without the engine's guarded copy (other than Linux, FreeBSD and
  macOS on x86_64 and aarch64) copy host files like engine files.
* A memory with a file mapping copies the guest buffers of every syscall
  instead of lending them, so that a fault is `EFAULT` and nothing else.

## munmap

`munmap` removes every mapping that overlaps the range. Shared objects
and files are taken out, and private pages are zeroed and given back to
the host.
The memory itself does not shrink: the range stays addressable and reads
as zero. A later `mmap` may reuse ranges that `mmap` grew. Parts of the
range that hold no mapping are left alone. A `len` of 0 returns `EINVAL`.

## mprotect

`mprotect` checks `prot` and records it for the mappings in the range.
Nothing is enforced yet.

## msync

`msync` writes shared host file mappings in the range back to their files.
Other mappings have nothing to write back. It returns `EINVAL` for
unknown flags or for `MS_ASYNC` together with `MS_SYNC`.

## madvise

`MADV_DONTNEED` shows a privately mapped file again, zeroes the other
private pages of the range and gives them back to the host. This works whether the pages are an `mmap` mapping or the
allocator's own memory. Shared objects keep their bytes, as on Linux. The
other advice values listed above are hints and do nothing. An unknown
advice returns `EINVAL`. A range that ends beyond the memory returns
`ENOMEM`.

## exec

`exec` starts the new program with a new memory, which has no mappings.
Its System V attachments detach, as they do when the process exits.

## System V shared memory

`shm_get`, `shm_at`, `shm_dt` and `shm_ctl` are in `wasix_32v1` and
`wasix_64v1`. libc's `shmget`, `shmat`, `shmdt` and `shmctl` call them.

| Name      | Parameters                                                 |
|-----------|------------------------------------------------------------|
| `shm_get` | `key: i32, size: size, flags: u32, ret_id: *i32`           |
| `shm_at`  | `id: i32, addr: ptr, flags: u32, ret_addr: *ptr`           |
| `shm_dt`  | `addr: ptr`                                                |
| `shm_ctl` | `id: i32, cmd: u32, buf: *shmid_ds`                        |

The constants are the Linux values: `IPC_PRIVATE` 0, `IPC_CREAT`
`0o1000`, `IPC_EXCL` `0o2000`, `IPC_RMID` 0, `IPC_SET` 1, `IPC_STAT` 2,
`SHM_LOCK` 11, `SHM_UNLOCK` 12, `SHM_RDONLY` `0o10000`, `SHM_RND`
`0o20000`, `SHM_REMAP` `0o40000`. `shm_ctl` ignores `IPC_64` (`0x100`)
in `cmd`.

The `shmid_ds` of the ABI is 72 bytes, the same in both modules. libc
copies it into its own `struct shmid_ds`.

| Offset | Field    | Type  |
|--------|----------|-------|
| 0      | `key`    | `i32` |
| 4      | `mode`   | `u32` |
| 8      | `uid`    | `u32` |
| 12     | `gid`    | `u32` |
| 16     | `cuid`   | `u32` |
| 20     | `cgid`   | `u32` |
| 24     | `cpid`   | `u32` |
| 28     | `lpid`   | `u32` |
| 32     | `segsz`  | `u64` |
| 40     | `atime`  | `i64` |
| 48     | `dtime`  | `i64` |
| 56     | `ctime`  | `i64` |
| 64     | `nattch` | `u64` |

* The segments belong to the runtime: every process that the runtime
  runs sees the same keys, like the processes of one machine.
* A segment is a host memory object, rounded up to 64 KiB pages.
  `shm_at` maps it shared, like `MAP_SHARED`. With `addr` 0 the engine
  places it as `mmap` does. Otherwise `addr` must be a 64 KiB page
  (`SHM_RND` rounds it down) that holds no mapping, unless `SHM_REMAP`
  is given.
* A fork child inherits the parent's attachments, and `nattch` counts
  them. An attachment ends with `shm_dt`, with a `munmap` or `MAP_FIXED`
  over its whole range, with `exec` and with the exit of the process.
* `IPC_RMID` removes the key at once. The segment goes with its last
  attachment, and until then `IPC_STAT` shows `SHM_DEST` (`0o1000`) in
  `mode`.
* `shm_dt` takes the address `shm_at` returned. Everything mapped over
  the range of that attachment comes out, and the range reads as zero.
* `IPC_SET` takes `uid`, `gid` and the low 9 bits of `mode`. WASIX has
  no users, so permissions are recorded but not checked. `SHM_RDONLY` is
  recorded but not enforced, like `prot`. `SHM_LOCK` and `SHM_UNLOCK`
  do nothing.

Limits: 4096 segments at once (`ENOSPC` past it) and half of the memory of
the host for one segment (`EINVAL`) and for all of them together
(`ENOMEM`). A host that cannot create another memory object also gives
`ENOMEM`.

Errors:

| Errno    | When                                                                     |
|----------|--------------------------------------------------------------------------|
| `ENOENT` | `shm_get` without `IPC_CREAT` for a key no segment has                   |
| `EEXIST` | `IPC_CREAT` with `IPC_EXCL` for a key a segment has                      |
| `EINVAL` | size 0 or above a limit or the existing segment, an unknown id or `cmd`, an unaligned or mapped `addr`, `shm_dt` where no attachment starts |
| `ENOSPC` | no segment ids left                                                      |
| `ENOMEM` | the total size limit, or no room in the memory                           |

## Hosts

Shared mappings need the sys backend on a Unix host (memfd on Linux,
`shm_open` elsewhere). On other hosts, a `MAP_SHARED` mapping returns
`ENOTSUP`. Private mappings work on all hosts.
