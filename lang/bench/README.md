Nine programs in iii, Kova, Blood and C: `IIIC=.. KOVA=.. BLOOD=.. python3 run.py [rounds]`.

The C, Kova and Blood programs are from the benchmark suite of [Kova](https://github.com/kovalang-org/kova), Apache-2.0 WITH LLVM-exception (`LICENSE-kova`). Two of the Blood programs, `lru` and `raytrace`, were changed here. The iii programs are written after them.

## How to read it

What a worker does most is to answer calls. `same-worker/` has one worker, written in the three languages, behind the same engine: at 64 callers the one in iii answers about 157,000 calls a second, Blood 83,000 and Kova 38,000 (`same-worker/results.txt`).

The nine programs are in two groups, because one average of all would hide where the time goes:

- `collections`: sort, map, lru, trees, sieve. iii is ahead here because of how it keeps data, and not because it makes better machine code: `sort_by` goes by the bytes of the keys (a radix sort), a `Bool[]` keeps one bit for each, and what a call makes goes in one step when the call ends. The C programs do the plain thing with `qsort` and `malloc`, so a C program that did the same should be as fast, and in `lru`, where both do the same work, C is a little ahead.
- `numbers`: raytrace, nbody, spectralnorm, mandelbrot. All four languages use LLVM or are C, and are as fast as each other. Which of them is first in one row changes from run to run.

`noise` says how far the rounds of one program lie apart. This machine is shared, so a difference smaller than that says nothing. C is compiled with the flags that iii uses, and memory is the most that the program itself had.

The last table is the time for one worker of that size. `check` and `dev` are what one waits for while writing. `release` is from nothing; after an edit only the changed part is made again.
