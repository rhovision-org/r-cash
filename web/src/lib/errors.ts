// Classify a failed signed write. The wasm layer surfaces chain errors as strings; the
// Rust messages are pinned by `write_error_messages_are_stable_for_clients`.

export type WriteErrorClass = "busy" | "rejected" | "unknown";

const BUSY =
  /rate.?limit|refused work under pressure|admission|http 429|http 503|\b429\b|\b503\b/i;

const REJECTED =
  /protocol refused|executed and failed|rejected the deploy|rejecteddeploys|merge-rejected|not in the deploy list|genesis mismatch|signing domain|invalid signature|shard metadata/i;

/**
 * A "busy" error is a definite pre-acceptance refusal (429/503/admission) and is safe to
 * retry with the same operation id. A "rejected" error is final. Anything else — including
 * a duplicate, a pending op or a timeout — is "unknown": the write may have happened, so it
 * must not be marked failed or resent blindly.
 */
export function classifyWriteError(message: string): WriteErrorClass {
  if (BUSY.test(message)) return "busy";
  if (REJECTED.test(message)) return "rejected";
  return "unknown";
}
