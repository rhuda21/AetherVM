# A faster Teto

AetherVM runs ARM apps with [Teto](https://github.com/denialwm/teto). This folder has our changes to
it, and what is needed to build, test and measure it without Android's own source code. Teto itself is
not in here.

## What the patch changes

- **Denser lookup table.** Each jump to a piece of translated code looks its address up in a table with
  an entry for every byte of ARM code. Instructions are 4 bytes long, so three of four entries were
  never used. This brings the most.
- **Direct jumps.** Settled pieces of code jump straight to each other where the target is always the
  same. The jumps are undone when the target changes or is thrown away, and before the process forks.
- **Shorter compare and branch.** A branch repeats the compare before it, instead of unpacking the
  stored flags.

In the benchmark, with an AMD Ryzen 3 3100:

| Functions | Teto | With the patch | |
|---|---|---|---|
| 64 | 15.4 ms | 14.0 ms | 9% less time |
| 768 | 25.1 ms | 22.1 ms | 12% less time |
| 5,952 | 157.4 ms | 129.8 ms | 18% less time |

In Roblox, jumps went from 17% to 12% of the time spent in translated code.

Set the Android property `berberis.link_regions` or `berberis.reuse_compares` to 0, and restart the
app, to turn the second or third change off.

## Building

Needed: Python 3.12 or later, Git, WSL with any Linux, and the Android SDK with its NDK and CMake. Set
`ANDROID_HOME` if the SDK is not in its usual place. Tried with NDK 30.

```powershell
python translator\fetch.py
```

```powershell
python translator\build.py
```

The first gets Teto and a few pieces of Android 17 into `target\teto`. The second prints where the
library is. To use it, shut Android down and copy it over
`images\cuttlefish\translator\system\lib64\libberberis_arm64.so`. Keep the original.

`python translator\build.py tests` makes a test program to run inside Android. One test wants the text
files from Teto's `decoder/arm64_test` and `heavy_optimizer/arm64` beside it, in the same folders.

## Measuring

Android must be running and reachable with adb. `AETHER_ADB=<port>` makes AetherVM open one.

```powershell
python translator\bench\bench.py 127.0.0.1:15555 original.so new.so
```

Games are a poor measure: what other players do changes the numbers more than the translator does.

## Licence

Teto has the Apache License 2.0, and so have the changes in `teto.patch`.
