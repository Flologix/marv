Your Bannerlord install looks vanilla (v1.4.8, no mods), but three settings in `engine_config.txt` stand out:

- `cheat_mode = 1`: cheats are on. Set it to 0 unless you want them.
- `max_framerate = 200` with `vertical_sync = 0` on 60 Hz monitors: the GPU renders frames the screens can't show. Cap it at 60 or turn vsync on.
- `max_simultaneous_ragdolls = -1`: unlimited ragdolls can cost frames in big battles.

Want me to dig deeper into any of these?
