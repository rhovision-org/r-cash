// Retry only a definite pre-acceptance refusal, and only with the same operation id.

import { classifyWriteError } from "./errors";

const DEFAULT_DELAYS = [500, 1500];

export interface RetryOptions {
  attempts?: number;
  sleep?: (millis: number) => Promise<void>;
}

/**
 * Re-run `run` while it fails with a `busy` classification. A `rejected` or `unknown`
 * outcome is never retried: a timeout may mean the write happened. The caller must reuse
 * the same opId so a repeated send is idempotent.
 */
export async function withBusyRetry<T>(
  run: () => Promise<T>,
  options: RetryOptions = {},
): Promise<T> {
  const attempts = Math.max(1, options.attempts ?? 3);
  const sleep =
    options.sleep ??
    ((millis: number) => new Promise<void>((resolve) => setTimeout(resolve, millis)));
  let last: unknown;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      return await run();
    } catch (error) {
      last = error;
      const message = error instanceof Error ? error.message : String(error);
      if (classifyWriteError(message) !== "busy" || attempt === attempts - 1) {
        throw error;
      }
      await sleep(DEFAULT_DELAYS[Math.min(attempt, DEFAULT_DELAYS.length - 1)]!);
    }
  }
  throw last;
}
