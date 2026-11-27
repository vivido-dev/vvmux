import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import test from "node:test";

const reference = fileURLToPath(new URL("../../../examples/plugins/typescript-agent/agent-utility.mjs", import.meta.url));

function action(name, input) {
  const child = spawnSync(process.execPath, [reference, name], {
    input: JSON.stringify(input),
    encoding: "utf8",
    timeout: 5_000,
  });
  assert.equal(child.status, 0, child.error?.message ?? child.stderr);
  return JSON.parse(child.stdout);
}

test("the reference test and summary actions run under this engine", () => {
  for (const status of [0, 7]) {
    const result = action("run-tests", {
      command: [process.execPath, "-e", `process.stderr.write("checked");process.exit(${status})`],
    });
    assert.equal(result.status, status);
    assert.equal(result.success, status === 0);
    assert.ok(result.duration_ms >= 0);
    const summary = action("summarize", { result });
    assert.equal(summary.summary, status === 0 ? "Checks passed" : "Checks failed with status 7: checked");
    assert.deepEqual(summary.durations, [result.duration_ms]);
  }
});
