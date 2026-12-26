import type { QueryClient } from "@tanstack/react-query";

type CoordinatorEntry = {
  queue: Promise<void>;
  version: number | null;
};

const coordinators = new WeakMap<QueryClient, Map<string, CoordinatorEntry>>();

function entryFor(queryClient: QueryClient, userId: string): CoordinatorEntry {
  let byUser = coordinators.get(queryClient);
  if (!byUser) {
    byUser = new Map<string, CoordinatorEntry>();
    coordinators.set(queryClient, byUser);
  }
  let entry = byUser.get(userId);
  if (!entry) {
    entry = { queue: Promise.resolve(), version: null };
    byUser.set(userId, entry);
  }
  return entry;
}

export function enqueueAccountPreferencesWrite<T>(
  queryClient: QueryClient,
  userId: string,
  task: () => Promise<T>,
): Promise<T> {
  const entry = entryFor(queryClient, userId);
  const run = entry.queue.catch(() => undefined).then(task);
  entry.queue = run.then(() => undefined, () => undefined);
  return run;
}

export function getKnownAccountPreferencesVersion(
  queryClient: QueryClient,
  userId: string,
): number | null {
  return coordinators.get(queryClient)?.get(userId)?.version ?? null;
}

export function setKnownAccountPreferencesVersion(
  queryClient: QueryClient,
  userId: string,
  version: number | null | undefined,
): void {
  if (typeof version !== "number") return;
  entryFor(queryClient, userId).version = version;
}

export function advanceKnownAccountPreferencesVersion(
  queryClient: QueryClient,
  userId: string,
  version: number | null | undefined,
): void {
  if (typeof version !== "number") return;
  const entry = entryFor(queryClient, userId);
  if (entry.version === null || version > entry.version) {
    entry.version = version;
  }
}
