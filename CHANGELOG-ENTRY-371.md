### Changed
- **Reasoning effort defaults to medium** (it was max). On everyday coding tasks max took 5–8 times as long and cost 4–10 times as much for the same results: three graded tasks on Claude Haiku 5.5 all passed at both levels. Claude Code ran the same model at medium. Set `reasoningEffort` in the config (or use `/think`) to raise it.
- **A level a model doesn't take goes to the nearest one it does, the higher on a tie, but max only when you ask for max** (it went to the highest at or below). DeepSeek V4.1 Flash, which takes low, high and max, gets high for medium, not low.
