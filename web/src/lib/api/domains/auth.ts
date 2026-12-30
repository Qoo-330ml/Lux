import type {
  AccountPreferences,
  AccountPreferencesUpdate,
  AccountProfile,
  AccountEmailVerificationResponse,
  AccountEmailVerificationResendResponse,
  AuthSession,
  UserInvitationAcceptanceInput,
  UserInvitationAcceptanceResponse,
  PublicUserRegistrationInput,
  PublicUserRegistrationResponse,
  PublicUserRegistrationEmailVerificationInput,
  PublicUserRegistrationEmailVerificationResponse,
  PublicUserRegistrationResendInput,
  RegistrationMode,
  AdminApiKey,
  AdminApiTokenListResponse,
  AdminApiTokenResponse,
  CreateAdminApiTokenInput,
  UpdateAdminApiTokenInput,
  DatabaseSetupInput,
  LibraryKind,
  UserLibraryOrder,
  UserLibraryOrderUpdate,
  UserPasswordChangeInput,
  LuxUser,
  LoginBackgroundResponse,
  SetupStatus,
  SetupDatabaseBackend,
  SetupDatabaseStatus,
  SetupCompleteResult,
  UserPlaybackSettings,
  UserPlaybackSettingsUpdate,
} from "../types";
import { ApiError, LuxApiTransport, csrfCookie, publicAuthEndpointPath, writeClientCookie, writeStoredCsrfToken } from "../transport";
import { clearStoredRecentSearches } from "../session";

export class AuthApiClient extends LuxApiTransport {
  setupStatus(options: { signal?: AbortSignal } = {}) {
    // The restart guide probes this endpoint while the process is down and needs
    // a short per-probe timeout, so the signal is forwarded. Every other caller
    // keeps calling setupStatus() with no argument.
    return this.request<SetupStatus>("/api/v1/setup/status", { signal: options.signal });
  }

  setupDatabaseStatus() {
    return this.request<SetupDatabaseStatus>("/api/v1/setup/database");
  }

  testDatabase(input: DatabaseSetupInput) {
    return this.request<{ ok: boolean; backend: SetupDatabaseBackend }>(
      "/api/v1/setup/database/test",
      { method: "POST", body: JSON.stringify(serializeDatabaseSetupInput(input)) },
    );
  }

  selectDatabase(input: DatabaseSetupInput) {
    return this.request<{
      selected: boolean;
      backend: SetupDatabaseBackend;
      restartRequired: boolean;
    }>("/api/v1/setup/database/select", {
      method: "POST",
      body: JSON.stringify(serializeDatabaseSetupInput(input)),
    });
  }

  restartSetupDatabase() {
    return this.request<{ restarting: boolean }>("/api/v1/setup/database/restart", {
      method: "POST",
    });
  }

  setup(input: {
    username: string;
    displayName?: string;
    password: string;
    firstLibrary?: {
      name: string;
      kind?: LibraryKind;
      realtimeWatchEnabled?: boolean;
      rootPath?: string;
    };
    libraryName?: string;
    libraryKind?: LibraryKind;
    libraryRoot?: string;
  }) {
    const trimmedLibraryName = input.firstLibrary?.name.trim() ?? input.libraryName?.trim() ?? "";
    const trimmedLibraryRoot = (input.firstLibrary?.rootPath ?? input.libraryRoot)?.trim() || undefined;
    const firstLibrary = trimmedLibraryName
      ? {
          name: trimmedLibraryName,
          kind: input.firstLibrary?.kind ?? input.libraryKind ?? "MIXED",
          ...(input.firstLibrary?.realtimeWatchEnabled !== undefined
            ? { realtimeWatchEnabled: input.firstLibrary.realtimeWatchEnabled }
            : {}),
          ...(trimmedLibraryRoot ? { rootPath: trimmedLibraryRoot } : {}),
        }
      : undefined;
    const payload = {
      username: input.username,
      ...(input.displayName !== undefined ? { displayName: input.displayName } : {}),
      password: input.password,
      ...(firstLibrary ? { firstLibrary } : {}),
    };
    return this.request<SetupCompleteResult>("/api/v1/setup/complete", {
      method: "POST",
      body: JSON.stringify(payload),
    });
  }

  login(username: string, password: string) {
    return this.request<{ user: LuxUser; csrfToken?: string }>("/api/v1/auth/login", {
      method: "POST",
      body: JSON.stringify({ username, password }),
    }).then((response) => {
      if (typeof response.csrfToken === "string" && response.csrfToken.length > 0) {
        // Only the CSRF nonce is client-readable; the session remains HttpOnly.
        writeStoredCsrfToken(response.csrfToken);
        writeClientCookie(csrfCookie, response.csrfToken);
      }
      return response.user;
    });
  }

  loginBackground() {
    return this.request<LoginBackgroundResponse>("/api/v1/auth/login-background");
  }

  async acceptUserInvitation(input: UserInvitationAcceptanceInput, sitePath = "") {
    const path = publicAuthEndpointPath(sitePath, "/api/v1/auth/invitations/accept");
    return this.request<UserInvitationAcceptanceResponse>(path, {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  submitPublicUserRegistration(input: PublicUserRegistrationInput, sitePath = "") {
    return this.requestPublicAuth<PublicUserRegistrationResponse>(
      sitePath,
      "/api/v1/auth/registrations",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  publicRegistrationSettings(sitePath = "") {
    return this.requestPublicAuth<{ registrationMode: RegistrationMode }>(
      sitePath,
      "/api/v1/auth/registrations/settings",
    );
  }

  verifyPublicUserRegistrationEmail(
    input: PublicUserRegistrationEmailVerificationInput,
    sitePath = "",
  ) {
    return this.requestPublicAuth<PublicUserRegistrationEmailVerificationResponse>(
      sitePath,
      "/api/v1/auth/registrations/verify-email",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  resendPublicUserRegistrationEmail(
    input: PublicUserRegistrationResendInput,
    idempotencyKey: string,
    sitePath = "",
  ) {
    return this.requestPublicAuth<PublicUserRegistrationResponse>(
      sitePath,
      "/api/v1/auth/registrations/resend",
      {
        method: "POST",
        headers: { "Idempotency-Key": idempotencyKey },
        body: JSON.stringify(input),
      },
    );
  }

  logout() {
    return this.request<void>("/api/v1/auth/logout", { method: "POST" })
      .catch((error: unknown) => {
        if (error instanceof ApiError && error.status === 401) {
          return;
        }
        throw error;
      })
      .then(() => {
        writeStoredCsrfToken(null);
        writeClientCookie(csrfCookie, "", 0);
        clearStoredRecentSearches();
      });
  }

  me() {
    return this.request<AuthSession>("/api/v1/auth/me");
  }

  accountProfile() {
    return this.request<{ user: AccountProfile }>("/api/v1/auth/profile");
  }

  accountPreferences() {
    return this.request<AccountPreferences>("/api/v1/auth/account-preferences");
  }

  updateAccountPreferences(input: AccountPreferencesUpdate) {
    return this.request<AccountPreferences>("/api/v1/auth/account-preferences", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  updateAccountProfile(input: { displayName: string; email?: string }) {
    return this.request<{ user: AccountProfile }>("/api/v1/auth/profile", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  resendAccountEmailVerification() {
    return this.request<AccountEmailVerificationResendResponse>(
      "/api/v1/auth/profile/email-verification/resend",
      { method: "POST" },
    );
  }

  verifyAccountEmail(input: { token: string }) {
    return this.request<AccountEmailVerificationResponse>(
      "/api/v1/auth/profile/email-verification/verify",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  userSettings() {
    return this.request<UserPlaybackSettings>("/api/v1/auth/settings");
  }

  updateUserSettings(input: UserPlaybackSettingsUpdate) {
    return this.request<UserPlaybackSettings>("/api/v1/auth/settings", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  updatePassword(input: UserPasswordChangeInput) {
    return this.request<void>("/api/v1/auth/password", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  libraryOrder() {
    return this.request<UserLibraryOrder>("/api/v1/auth/library-order");
  }

  updateLibraryOrder(input: UserLibraryOrderUpdate) {
    return this.request<UserLibraryOrder>("/api/v1/auth/library-order", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  adminApiKey() {
    return this.request<AdminApiKey>("/api/v1/admin/api-key");
  }

  rotateAdminApiKey() {
    return this.request<AdminApiKey>("/api/v1/admin/api-key/rotate", { method: "POST" });
  }

  revokeAdminApiKey() {
    return this.request<void>("/api/v1/admin/api-key", { method: "DELETE" });
  }

  adminApiTokens() {
    return this.request<AdminApiTokenListResponse>("/api/v1/admin/api-tokens");
  }

  createAdminApiToken(input: CreateAdminApiTokenInput) {
    return this.request<AdminApiTokenResponse>("/api/v1/admin/api-tokens", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  updateAdminApiToken(id: string, input: UpdateAdminApiTokenInput) {
    return this.request<AdminApiTokenResponse>(`/api/v1/admin/api-tokens/${encodeURIComponent(id)}`, {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  rotateAdminApiToken(id: string) {
    return this.request<AdminApiTokenResponse>(`/api/v1/admin/api-tokens/${encodeURIComponent(id)}/rotate`, {
      method: "POST",
    });
  }

  deleteAdminApiToken(id: string) {
    return this.request<void>(`/api/v1/admin/api-tokens/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
  }

  avatarUrl(cacheKey?: string) {
    return `/api/v1/auth/avatar${cacheKey ? `?v=${encodeURIComponent(cacheKey)}` : ""}`;
  }

  uploadAvatar(file: File) {
    return this.request<{ avatarUrl: string }>("/api/v1/auth/avatar", {
      method: "PUT",
      headers: { "Content-Type": file.type || "application/octet-stream" },
      body: file,
    });
  }
}

function serializeDatabaseSetupInput(input: DatabaseSetupInput) {
  if (input.backend === "SQLITE") {
    return { backend: "SQLITE" as const };
  }
  const { sslMode, ...rest } = input;
  return {
    ...rest,
    ssl_mode: sslMode,
  };
}
