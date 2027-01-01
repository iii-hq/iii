# Editions of iii

A worker says in `iii.worker.yaml` which edition of the language it is written for: `edition: 1`. Without that line it is edition 1, the first. A compiler knows every edition up to its own, and refuses a newer one.

## What an edition promises

A worker that an edition accepts builds in every later compiler, and does the same there:

- **The language.** What compiles goes on compiling, and means the same.
- **The library.** All that is in `editions/1/library.txt` stays, with the same names, parameters, answers and errors.
- **What others see.** The interface of a worker that has not changed says all that it said: functions, types, errors, effects and grades. Callers in any language notice nothing.
- **What is on the disk.** The files of `memory<T>("..")` and of folders are read by every later compiler.

Workers of different editions call each other and can be in one program, since an edition is about the text of one worker and not about the mesh.

## What can still change in an edition

- More is accepted: new functions in the library, new syntax where there was an error. A name that a worker gives itself goes before the one in the library, so a new function breaks no worker.
- The words of errors and warnings, how `iiic fmt` writes a file, speed, memory, and the limits in `lang/README.md`.
- What a worker does is wrong and not as documented, or lets through what a rule forbids. Then the fault is fixed, and `iiic check` says what to write.
- An interface can say more, such as a new field. An effect that the compiler missed is added, because a grade has to be true.

Anything else waits for the next edition. `iiic` then knows both, and a worker moves when its author changes the line.

## How it is kept

`editions/1/` has workers as they were when the edition was frozen, with two of the pilots among them, `state` and `cron`. Nothing in there changes any more, and workers are only added. `python3 tests/editions.py` builds each, runs its tests, compares its interface with the one kept there, and reads a file that the first compiler wrote. `cargo test` compares the library. The random programs of `tests/same.py` have their answers from Python, so they hold for every later compiler too.
