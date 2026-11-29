import { AdminOperationsApiClient } from "./domains/admin-operations";
export { ApiError } from "./transport";
export type {
  LibrarySortBy,
  LibrarySortOrder,
  LibraryItemsOptions,
  AdminDirectoryEntry,
  AdminDirectoryPage,
} from "./types";

export class LuxApiClient extends AdminOperationsApiClient {}

export const api = new LuxApiClient();
