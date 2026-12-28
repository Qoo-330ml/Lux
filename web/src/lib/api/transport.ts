import type {
  ApiErrorBody,
} from "./types";

export const csrfCookie = "lux_csrf";
const csrfTokenStorageKey = "lux_csrf_token";
const deviceIdStorageKey = "lux_device_id";
const deviceIdPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const HOME_REQUEST_TIMEOUT_MS = 15_000;
let inMemoryCsrfToken = "";
let inMemoryDeviceId = "";

function createClientDeviceId(): string {
  try {
    if (typeof globalThis.crypto === "undefined") return "";
    const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
  } catch {
    return "";
  }
}

function readClientDeviceId(): string {
  try {
    if (typeof localStorage !== "undefined") {
      const stored = localStorage.getItem(deviceIdStorageKey);
      if (stored && deviceIdPattern.test(stored)) return stored;
    }
  } catch {
    // Storage restrictions should not prevent an API request.
  }

  if (inMemoryDeviceId) {
    try {
      if (typeof localStorage !== "undefined") {
        localStorage.setItem(deviceIdStorageKey, inMemoryDeviceId);
      }
    } catch {
      // Keep the existing process-local ID when storage remains blocked.
    }
    return inMemoryDeviceId;
  }
  const generated = createClientDeviceId();
  if (!generated) return "";
  inMemoryDeviceId = generated;

  try {
    if (typeof localStorage !== "undefined") {
      localStorage.setItem(deviceIdStorageKey, generated);
    }
  } catch {
    // Keep the ID in memory for this page lifetime when storage is unavailable.
  }
  return generated;
}

export function withHomeRequestTimeout<T>(
  request: (signal: AbortSignal) => Promise<T>,
  signal?: AbortSignal,
): Promise<T> {
  const controller = new AbortController();
  let timedOut = false;
  const abortFromCaller = () => controller.abort(signal?.reason);
  if (signal?.aborted) {
    abortFromCaller();
  } else {
    signal?.addEventListener("abort", abortFromCaller, { once: true });
  }
  const timeout = globalThis.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, HOME_REQUEST_TIMEOUT_MS);

  return request(controller.signal)
    .catch((error: unknown) => {
      if (timedOut) throw new Error("首页请求超时，请重试");
      throw error;
    })
    .finally(() => {
      globalThis.clearTimeout(timeout);
      signal?.removeEventListener("abort", abortFromCaller);
    });
}

export class ApiError extends Error {
  readonly code: string;
  readonly requestId?: string;
  readonly status: number;

  constructor(
    message: string,
    options: { code?: string; requestId?: string; status: number },
  ) {
    super(message);
    this.name = "ApiError";
    this.code = options.code ?? "UNKNOWN";
    this.requestId = options.requestId;
    this.status = options.status;
  }
}

export function publicAuthEndpointPath(sitePath: string, endpoint: string): string {
  const prefix = sitePath.replace(/\/+$/, "");
  if (!/^(?:\/[^/?#\\\s]+)*$/.test(prefix)) {
    throw new ApiError("站点路径无效", { code: "INVALID_REQUEST", status: 400 });
  }
  return prefix + endpoint;
}

function readCookie(name: string): string {
  if (typeof document === "undefined") return "";
  try {
    const value = document.cookie
      .split(";")
      .map((part) => part.trim())
      .find((part) => part.startsWith(`${name}=`));
    return value ? decodeURIComponent(value.slice(name.length + 1)) : "";
  } catch {
    return "";
  }
}

export function writeClientCookie(name: string, value: string, maxAge?: number) {
  if (typeof document === "undefined") return;
  const maxAgeAttribute = maxAge === undefined ? "" : ` Max-Age=${maxAge};`;
  const secureAttribute = typeof window !== "undefined" && window.location.protocol === "https:"
    ? "; Secure"
    : "";
  try {
    document.cookie = `${name}=${encodeURIComponent(value)}; Path=/;${maxAgeAttribute} SameSite=Lax${secureAttribute}`;
  } catch {
    // Privacy mode may reject client cookie writes; the in-memory nonce remains usable.
  }
}

function readStoredCsrfToken(): string {
  try {
    if (typeof localStorage === "undefined") return "";
    return localStorage.getItem(csrfTokenStorageKey) ?? "";
  } catch {
    return "";
  }
}

export function writeStoredCsrfToken(value: string | null) {
  inMemoryCsrfToken = value ?? "";
  try {
    if (typeof localStorage === "undefined") return;
    if (value) {
      localStorage.setItem(csrfTokenStorageKey, value);
    } else {
      localStorage.removeItem(csrfTokenStorageKey);
    }
  } catch {
    // Private browsing and restrictive storage policies must not break login.
  }
}

export function readCsrfToken(): string {
  return readStoredCsrfToken() || readCookie(csrfCookie) || inMemoryCsrfToken;
}

async function readJson<T>(response: Response): Promise<T | undefined> {
  if (response.status === 204) return undefined;
  return (await response.json().catch(() => undefined)) as T | undefined;
}

export class LuxApiTransport {
  async request<T>(path: string, options: RequestInit = {}): Promise<T> {
    const method = options.method?.toUpperCase() ?? "GET";
    const headers = new Headers(options.headers);
    headers.set("Accept", "application/json");
    const deviceId = readClientDeviceId();
    if (deviceId) headers.set("X-Lux-Device-Id", deviceId);
    if (options.body && !headers.has("Content-Type")) {
      headers.set("Content-Type", "application/json");
    }
    if (method !== "GET" && method !== "HEAD") {
      const csrf = readCsrfToken();
      if (csrf) headers.set("X-CSRF-Token", csrf);
    }

    const response = await fetch(path, {
      ...options,
      credentials: "same-origin",
      headers,
    });
    return this.decodeResponse<T>(response);
  }

  protected async requestPublic<T>(path: string, options: RequestInit = {}): Promise<T> {
    const headers = new Headers(options.headers);
    headers.set("Accept", "application/json");
    if (options.body && !headers.has("Content-Type")) {
      headers.set("Content-Type", "application/json");
    }
    const response = await fetch(path, {
      ...options,
      credentials: "omit",
      headers,
    });
    return this.decodeResponse<T>(response);
  }

  protected async requestPublicAuth<T>(
    sitePath: string,
    endpoint: string,
    options: RequestInit = {},
  ): Promise<T> {
    const path = publicAuthEndpointPath(sitePath, endpoint);
    return this.requestPublic<T>(path, options);
  }

  protected async requestBlob(path: string, accept: string): Promise<Blob> {
    const headers = new Headers({ Accept: accept });
    const deviceId = readClientDeviceId();
    if (deviceId) headers.set("X-Lux-Device-Id", deviceId);
    const response = await fetch(path, {
      credentials: "same-origin",
      headers,
    });
    if (!response.ok) {
      await this.throwApiError(response);
    }
    return response.blob();
  }

  private async throwApiError(response: Response, preReadBody?: ApiErrorBody): Promise<never> {
    const body = preReadBody ?? (await readJson<ApiErrorBody>(response));
    const rawError = body && "error" in body ? body.error : undefined;
    const message = typeof rawError === "string"
      ? rawError
      : rawError?.message ?? "请求失败";
    throw new ApiError(
      message,
      {
        code: typeof rawError === "object" && rawError ? rawError.code : undefined,
        requestId: typeof rawError === "object" && rawError ? rawError.requestId : undefined,
        status: response.status,
      },
    );
  }

  private async decodeResponse<T>(response: Response): Promise<T> {
    const body = await readJson<T & ApiErrorBody>(response);
    if (!response.ok) {
      await this.throwApiError(response, body);
    }
    return body as T;
  }
}
