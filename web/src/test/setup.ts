import "@testing-library/jest-dom/vitest";
import "fake-indexeddb/auto";
import { cleanup } from "@testing-library/react";
import { afterEach, vi } from "vitest";
import { resetDb } from "../lib/db";
import { resetWallet } from "./render";

// Teardown is ordered: stop owners (unmount effects), lock the wasm client, then close the
// local database. Every test gets a fresh database so a pending receipt cannot leak.
afterEach(async () => {
  cleanup();
  resetWallet();
  localStorage.clear();
  vi.unstubAllGlobals();
  await resetDb();
});
