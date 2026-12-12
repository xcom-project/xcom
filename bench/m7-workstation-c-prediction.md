## Prediction, written before round 1

Written 2026-11-15, after the thread speed, admission and prep checks and before any round. Committed with the commit that holds this file; the commit time is the evidence that it came first.

Setup: home workstation-a (6-core x86-64, 12 threads, shared with other work), worker workstation-c (32-thread x86-64, 32 threads, held for this run), compile speed per thread 1.20 against home (45 runs of `bench/m7_thread_speed.py`, median 0.46 CPU s on workstation-c against 0.55 on workstation-a, toolchain 1.99.1 on both).

**The pool still loses to split with a faster, wider worker. Median `ratio_split` 1.2 to 1.5 (centre 1.3); median `ratio_one` 1.0 to 1.3, so no Go; the tail row stays above 1.0.**

Why:

- Most of the capacity sits on the worker: workstation-c offers about 32 threads at 1.2 times home's speed, home about 11 threads at best. Pooling at no cost cannot beat the better single box (workstation-c alone) by more than 1 / (1 + 11 / 38) = 0.78. The Go line is 0.87, so a tax above about 11 % on the placed work removes the win. The fitted tax (`bench/data/m7/tax-fit.json`) is a fixed 0.155 s plus 5.5 % per placed process, which is 31 % of a median 0.61 s unit. The workstation-b run won at 0.694 because workstation-b was the weaker box and home had threads to spare to carry the tax.
- Split puts whole builds on workstation-c (the simulator picks nushell and tracker) and pays no tax. With 32 threads every build there is limited by its critical path, and split gets workstation-c's speed on that path while the pool pays the tax on the same chain.
- Only rustc moves. Build scripts, linking and proc-macro hosts stay on the 12-thread home, and that serial share is a larger part of the pool's time when rustc runs faster.
- The simulator agrees at a quiet moment (dry run of `bench/m7_decide.sh`, 2026-11-15 04:48 on the boxes' clocks, home 11.0 of 12 threads, workstation-c 32.0 of 32, sigma 1.20): home alone 319.2 s, workstation-c alone 136.3 s, split 128.8 s, pool 170.1 s, `ratio_one` 1.248, `ratio_split` 1.320. In the workstation-b run the simulator predicted `ratio_split` 1.01 and 1.04 and the machines gave 1.214, so I expect the measured split ratio to sit above the simulator's, not below.

What would show me wrong: a median `ratio_split` at or under 1.05, which would mean the tax is smaller than workstation-b's showed and the pool turns spare home threads into real gain.
