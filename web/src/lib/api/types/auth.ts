export type SetupStatus = {
  initialized: boolean;
};

export type SetupDatabaseBackend = "SQLITE" | "POSTGRES" | "POSTGRESQL";

export type SetupDatabaseStatus = {
  configured: boolean;
  backend?: SetupDatabaseBackend | null;
  currentBackend: SetupDatabaseBackend;
  restartRequired: boolean;
};

export type DatabaseSetupInput =
  | { backend: "SQLITE" }
  | {
      backend: "POSTGRESQL";
      host: string;
      port: number;
      database: string;
      username: string;
      password: string;
      sslMode: "disable" | "prefer" | "require" | "verify-ca" | "verify-full";
    };


export type LuxUser = {
  id: string;
  usernameNormalized: string;
  displayName?: string | null;
  canManageServer?: boolean;
  canRemoteAccess?: boolean;
  canDownload?: boolean;
};

// Body of POST /api/v1/setup/complete (docs/SETUP-RESTART-DESIGN.md §4/§5).
// `restarting` is optional on purpose: backends that cannot schedule a restart
// (or older builds) omit it, and the page then behaves as it did before.
export type SetupCompleteResult = {
  user: LuxUser;
  restarting?: boolean;
};

export type UserPlaybackSettings = {
  playedPercent: number;
  preferencesVersion?: number;
  useAdminLibraryOrder?: boolean;
  libraryOrderForced?: boolean;
};

export type UserPlaybackSettingsUpdate = Partial<Pick<UserPlaybackSettings, "playedPercent" | "useAdminLibraryOrder">> & {
  expectedVersion?: number;
};

export type AccountPreferences = {
  theme: "light" | "dark";
  accentColor: "silver" | "podcast" | "berry" | "ocean" | "amber" | "mint";
  showMediaLibraries: boolean;
  showContinueWatching: boolean;
  audioLanguage: string;
  subtitleLanguage: string;
  autoPlayNextEpisode: boolean;
  libraryOrder: string[];
  playedPercent: number;
  version: number;
  updatedAt: number | null;
};

export type AccountPreferencesUpdate = Omit<AccountPreferences, "version" | "updatedAt"> & {
  expectedVersion: number;
};

export type UserLibraryOrder = {
  libraryOrder: string[];
  preferencesVersion?: number;
};

export type UserLibraryOrderUpdate = Pick<UserLibraryOrder, "libraryOrder"> & {
  expectedVersion?: number;
};

export type UserPasswordChangeInput = {
  currentPassword: string;
  newPassword: string;
};

export type AuthSession = {
  user: LuxUser;
  serverName?: string | null;
  /** The administrator global image variant switch is on. */
  imageVariantsEnabled?: boolean;
};

export type UserInvitationAcceptanceInput = {
  token: string;
  username: string;
  displayName?: string;
  password: string;
};

export type UserInvitationAcceptanceResponse = {
  created: true;
};

export type PublicUserRegistrationInput = {
  email: string;
  username: string;
  displayName?: string;
  password: string;
};

export type PublicUserRegistrationResponse = {
  accepted: true;
  message: string;
};

export type PublicUserRegistrationEmailVerificationInput = {
  token: string;
};

export type PublicUserRegistrationEmailVerificationResponse = {
  verified: true;
  status: "PENDING_APPROVAL";
};

export type PublicUserRegistrationResendInput = {
  email: string;
};

export type AccountProfile = LuxUser & {
  email?: string | null;
  emailVerifiedAt?: number | null;
  pendingEmail?: string | null;
};

export type AccountEmailVerificationResponse = {
  verified: true;
};

export type AccountEmailVerificationResendResponse = {
  accepted: true;
};

export type LoginBackgroundSource = "STATIC" | "RECENTLY_ADDED" | `PLUGIN:${string}`;

export type LoginBackgroundItem = {
  imageUrl: string;
  title?: string;
  copyrightNotice?: string;
  attributionUrl?: string;
  licenseUrl?: string;
};

export type LoginBackgroundResponse =
  | { source: "STATIC" | "RECENTLY_ADDED"; images: string[] }
  | PluginLoginBackgroundResponse;

export type PluginLoginBackgroundResponse = {
  source: `PLUGIN:${string}`;
  contentKind: "POSTER_FEED" | "HERO_IMAGE" | "SINGLE_POSTER" | "SINGLE_IMAGE";
  sourceName: string;
  copyrightNotice?: string;
  items: LoginBackgroundItem[];
};

export type AdminApiKey = {
  configured: boolean;
  apiKey?: string | null;
};

export type ApiTokenScope = "admin" | "share_transfer" | "webhook";

export type AdminApiToken = {
  id: string;
  name: string;
  token: string;
  scopes: ApiTokenScope[];
  createdAt: string;
};

export type AdminApiTokenListResponse = {
  tokens: AdminApiToken[];
};

export type AdminApiTokenResponse = {
  token: AdminApiToken;
};

export type CreateAdminApiTokenInput = {
  name: string;
  scopes: ApiTokenScope[];
};

export type UpdateAdminApiTokenInput = {
  name?: string;
  scopes?: ApiTokenScope[];
};
