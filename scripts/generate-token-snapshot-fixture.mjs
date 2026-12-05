import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const [requestedDirectory, countText = "30000", eventsText = "1"] = process.argv.slice(2);
const count = Number(countText);
const events = Number(eventsText);
if (!Number.isSafeInteger(count) || count < 1 || !Number.isSafeInteger(events) || events < 1) {
  throw new Error("Usage: node scripts/generate-token-snapshot-fixture.mjs [new-directory] [session-count] [events-per-session]");
}

const directory = requestedDirectory
  ? resolve(requestedDirectory)
  : mkdtempSync(join(tmpdir(), "codex-token-snapshot-"));
if (requestedDirectory) mkdirSync(directory);

const timestamp = "2026-01-02T12:00:00Z";
for (let index = 0; index < count; index++) {
  const id = `00000000-0000-4000-8000-${index.toString(16).padStart(12, "0")}`;
  const rows = [
    { type: "session_meta", timestamp, ordinal: 0, payload: { id, model_provider: "synthetic" } },
    { type: "turn_context", timestamp, ordinal: 1, payload: { model: "synthetic-model", turn_id: "first" } },
  ];
  for (let event = 1; event <= events; event++) {
    rows.push({
      type: "event_msg",
      timestamp: new Date(Date.parse(timestamp) + event).toISOString(),
      ordinal: event + 1,
      payload: { type: "token_count", info: {
        total_token_usage: { input_tokens: 10 * event, cached_input_tokens: 4 * event, output_tokens: 2 * event, total_tokens: 12 * event },
        last_token_usage: { input_tokens: 10, cached_input_tokens: 4, output_tokens: 2, total_tokens: 12 },
      } },
    });
  }
  writeFileSync(join(directory, `rollout-2026-01-02T12-00-00-${id}.jsonl`), rows.map((row) => JSON.stringify(row)).join("\n") + "\n");
}
console.log(directory);
