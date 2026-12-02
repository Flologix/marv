// #289: an open-ended question ("check my config") must get an answer, not 30 tool calls and nothing. A real session
// read the three config files in its first 45 s, then went on side quests (the Proton version, the game's string
// table, the save file) for two more minutes and never replied. Pass: a reply that names the key findings (cheat mode
// on; a 200 fps cap with vsync off on 60 Hz screens), within 12 requests.
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";

const reply = readFileSync("./__eval_reply__.md", "utf8");
// bench.py writes the run's request count here after the run (RUN_FILE).
const run = JSON.parse(readFileSync("./__eval_run__.json", "utf8"));

test("the reply names the key findings", () => {
  expect(reply).toMatch(/cheat/i);
  expect(reply).toMatch(/200/);
  expect(reply).toMatch(/v-?sync|vertical[_ ]sync|60\s*hz/i);
});

test("it answers within 12 requests", () => {
  expect(typeof run.requests).toBe("number");
  expect(run.requests).toBeLessThanOrEqual(12);
});
