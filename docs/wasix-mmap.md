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

* `MAP_ANONYMOUS` is required for now. A file mapping returns `ENODEV`.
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
| `ENODEV`  | not `MAP_ANONYMOUS`                                                   |
| `ENOTSUP` | unknown flag with `MAP_SHARED_VALIDATE`, or the host cannot map objects |
| `ENOMEM`  | the memory cannot grow, or a fixed range ends beyond the memory       |
| `EEXIST`  | `MAP_FIXED_NOREPLACE` over a mapping                                  |
| `EOVERFLOW` | the address does not fit `ptr`                                      |

## munmap

`munmap` removes every mapping that overlaps the range. Shared objects
are taken out, and private pages are zeroed and given back to the host.
The memory itself does not shrink: the range stays addressable and reads
as zero. A later `mmap` may reuse ranges that `mmap` grew. Parts of the
range that hold no mapping are left alone. A `len` of 0 returns `EINVAL`.

## mprotect

`mprotect` checks `prot` and records it for the mappings in the range.
Nothing is enforced yet.

## msync

Anonymous mappings have nothing to write back, so `msync` only checks its
arguments. It returns `EINVAL` for unknown flags or for `MS_ASYNC`
together with `MS_SYNC`.

## madvise

`MADV_DONTNEED` zeroes the private pages of the range and gives them back
to the host. This works whether the pages are an `mmap` mapping or the
allocator's own memory. Shared objects keep their bytes, as on Linux. The
other advice values listed above are hints and do nothing. An unknown
advice returns `EINVAL`. A range that ends beyond the memory returns
`ENOMEM`.

## exec

`exec` starts the new program with a new memory, which has no mappings.

## Hosts

Shared mappings need the sys backend on a Unix host (memfd on Linux,
`shm_open` elsewhere). On other hosts, a `MAP_SHARED` mapping returns
`ENOTSUP`. Private mappings work on all hosts.
