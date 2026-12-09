// IndexedDB storage for encrypted keystores and the local activity journal.
// No plaintext secret, mnemonic or password is ever written here.

const DB_NAME = "rcash";
const DB_VERSION = 1;

export interface StoredKeystore {
  address: string;
  document: string;
  createdAt: number;
}

export interface JournalEntry {
  id: string;
  kind: string;
  deployId?: string;
  summary: string;
  createdAt: number;
  /** Transfer handle, asset, amount and expiry for payment entries. */
  transfer?: string;
  asset?: string;
  amount?: string;
  expiry?: number;
  opId?: string;
  recipient?: string;
  status?: "pending" | "submitted" | "confirmed" | "failed" | "unknown";
  /** The chain identity the write was made under, when the client has one. */
  scheme?: "domainV1" | "legacyPreD1";
  shardId?: string;
  networkId?: string | null;
  genesisHash?: string | null;
  /** Why a definite refusal failed, or what an unknown outcome is waiting on. */
  failure?: string;
  lastCheckedAt?: number;
}

function open(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DB_NAME, DB_VERSION);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains("keystores")) {
        db.createObjectStore("keystores", { keyPath: "address" });
      }
      if (!db.objectStoreNames.contains("journal")) {
        db.createObjectStore("journal", { keyPath: "id" });
      }
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
    request.onblocked = () =>
      reject(new Error("the local database is blocked by another tab"));
  });
}

async function transaction<T>(
  store: string,
  mode: IDBTransactionMode,
  run: (objectStore: IDBObjectStore) => IDBRequest<T>,
): Promise<T> {
  const db = await open();
  return new Promise((resolve, reject) => {
    let value!: T;
    let failure: DOMException | null = null;
    const tx = db.transaction(store, mode);
    // Resolve only when the transaction commits, not when the request succeeds: a write
    // that never commits must reject, or a receipt could be lost.
    tx.oncomplete = () => {
      db.close();
      resolve(value);
    };
    const abort = () => {
      db.close();
      reject(failure ?? tx.error ?? new Error("the local database transaction aborted"));
    };
    tx.onerror = () => {
      failure = tx.error;
      abort();
    };
    tx.onabort = abort;
    const request = run(tx.objectStore(store));
    request.onsuccess = () => {
      value = request.result as T;
    };
    request.onerror = () => {
      failure = request.error;
    };
  });
}

export function saveKeystore(address: string, document: string): Promise<unknown> {
  const entry: StoredKeystore = { address, document, createdAt: Date.now() };
  return transaction("keystores", "readwrite", (store) => store.put(entry));
}

export function loadKeystore(address: string): Promise<StoredKeystore | undefined> {
  return transaction("keystores", "readonly", (store) => store.get(address));
}

export function listKeystores(): Promise<StoredKeystore[]> {
  return transaction("keystores", "readonly", (store) => store.getAll());
}

export function addJournal(entry: JournalEntry): Promise<unknown> {
  return transaction("journal", "readwrite", (store) => store.put(entry));
}

export function listJournal(): Promise<JournalEntry[]> {
  return transaction("journal", "readonly", (store) => store.getAll());
}

/**
 * Merge `patch` into one journal entry in a single transaction. Resolves only after the
 * commit, so a caller can trust that the receipt change is durable.
 */
export async function updateJournal(
  id: string,
  patch: Partial<JournalEntry>,
): Promise<JournalEntry> {
  const db = await open();
  return new Promise((resolve, reject) => {
    let updated: JournalEntry | undefined;
    let failure: DOMException | null = null;
    const tx = db.transaction("journal", "readwrite");
    const store = tx.objectStore("journal");
    const get = store.get(id);
    get.onsuccess = () => {
      const existing = get.result as JournalEntry | undefined;
      if (!existing) {
        failure = new DOMException(`journal entry ${id} no longer exists`);
        tx.abort();
        return;
      }
      updated = { ...existing, ...patch, id };
      store.put(updated);
    };
    get.onerror = () => {
      failure = get.error ?? null;
    };
    tx.oncomplete = () => {
      db.close();
      resolve(updated!);
    };
    const abort = () => {
      db.close();
      reject(failure ?? tx.error ?? new Error("the journal update aborted"));
    };
    tx.onerror = () => {
      failure = tx.error;
      abort();
    };
    tx.onabort = abort;
  });
}

/**
 * Delete the local database. Used by tests; never called by the app.
 *
 * A blocked delete stays pending until the open connection closes, and then resolves. Do
 * not resolve on `onblocked`: that would leave a stale database behind and leak state into
 * the next test.
 */
export function resetDb(): Promise<void> {
  return new Promise((resolve) => {
    const request = indexedDB.deleteDatabase(DB_NAME);
    request.onsuccess = () => resolve();
    request.onerror = () => resolve();
  });
}
