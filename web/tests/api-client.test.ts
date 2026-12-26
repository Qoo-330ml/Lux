import { beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, LuxApiClient } from "../src/lib/api/client";

function installCookieDocument(initialCookie: string) {
  const documentDescriptor = Object.getOwnPropertyDescriptor(globalThis, "document");
  let cookie = initialCookie;
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {
      get cookie() {
        return cookie;
      },
      set cookie(value: string) {
        cookie = value;
      },
    },
  });
  return {
    current: () => cookie,
    restore: () => {
      if (documentDescriptor) {
        Object.defineProperty(globalThis, "document", documentDescriptor);
      } else {
        Reflect.deleteProperty(globalThis, "document");
      }
    },
  };
}

function installLocalStorage(initialValue: string | null) {
  const storageDescriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  let value = initialValue;
  let deviceId: string | null = null;
  const writes: string[] = [];
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem(key: string) {
        if (key === "lux_csrf_token") return value;
        if (key === "lux_device_id") return deviceId;
        return null;
      },
      setItem(key: string, nextValue: string) {
        writes.push(`${key}=${nextValue}`);
        if (key === "lux_csrf_token") value = nextValue;
        if (key === "lux_device_id") deviceId = nextValue;
      },
      removeItem(key: string) {
        if (key === "lux_csrf_token") value = null;
        if (key === "lux_device_id") deviceId = null;
      },
    },
  });
  return {
    current: () => value,
    deviceId: () => deviceId,
    writes: () => writes,
    restore: () => {
      if (storageDescriptor) {
        Object.defineProperty(globalThis, "localStorage", storageDescriptor);
      } else {
        Reflect.deleteProperty(globalThis, "localStorage");
      }
    },
  };
}

function installBlockedClientState() {
  const documentDescriptor = Object.getOwnPropertyDescriptor(globalThis, "document");
  const storageDescriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {
      get cookie() {
        return "";
      },
      set cookie(_value: string) {
        throw new Error("client cookies blocked");
      },
    },
  });
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem() {
        throw new Error("localStorage blocked");
      },
      setItem() {
        throw new Error("localStorage blocked");
      },
      removeItem() {
        throw new Error("localStorage blocked");
      },
    },
  });
  return () => {
    if (documentDescriptor) {
      Object.defineProperty(globalThis, "document", documentDescriptor);
    } else {
      Reflect.deleteProperty(globalThis, "document");
    }
    if (storageDescriptor) {
      Object.defineProperty(globalThis, "localStorage", storageDescriptor);
    } else {
      Reflect.deleteProperty(globalThis, "localStorage");
    }
  };
}

describe("LuxApiClient", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("sends same-origin JSON requests and returns the decoded payload", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ initialized: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );

    const result = await new LuxApiClient().setupStatus();

    expect(result).toEqual({ initialized: true });
    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/setup/status");
    expect(options?.credentials).toBe("same-origin");
    expect((options?.headers as Headers).get("Accept")).toBe("application/json");
  });

  it("sends and persists one random device ID across API requests", async () => {
    const storage = installLocalStorage(null);
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );

    try {
      const client = new LuxApiClient();
      await client.request("/api/v1/device-probe");
      const firstId = (fetchMock.mock.calls[0]?.[1]?.headers as Headers).get("X-Lux-Device-Id");

      expect(firstId).toMatch(
        /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
      );
      expect(storage.deviceId()).toBe(firstId);

      await client.request("/api/v1/second-device-probe");
      const secondId = (fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-Lux-Device-Id");
      expect(secondId).toBe(firstId);
    } finally {
      storage.restore();
    }
  });

  it("continues requests with one temporary device ID when browser storage is blocked", async () => {
    const restoreClientState = installBlockedClientState();
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );

    try {
      const client = new LuxApiClient();
      await client.request("/api/v1/device-probe");
      await client.request("/api/v1/second-device-probe");
      const firstId = (fetchMock.mock.calls[0]?.[1]?.headers as Headers).get("X-Lux-Device-Id");
      const secondId = (fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-Lux-Device-Id");

      expect(firstId).toMatch(
        /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
      );
      expect(secondId).toBe(firstId);
    } finally {
      restoreClientState();
    }
  });

  it("reads content restriction index readiness from the admin endpoint", async () => {
    const status = { totalItems: 12, indexedItems: 10, pendingItems: 2 };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(status), { status: 200 }),
    );

    await expect(new LuxApiClient().adminContentRestrictionIndexStatus()).resolves.toEqual(status);

    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/admin/content-restriction-index");
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
  });

  it("reads and updates admin user content restrictions", async () => {
    const input = {
      expectedVersion: 0,
      ratingSystem: "MPA" as const,
      maximumRating: "PG-13",
      allowUnrated: false,
      allowedTags: ["action"],
      blockedTags: ["horror"],
    };
    const policy = {
      ratingSystem: input.ratingSystem,
      maximumRating: input.maximumRating,
      allowUnrated: input.allowUnrated,
      allowedTags: input.allowedTags,
      blockedTags: input.blockedTags,
      version: 1,
      updatedAt: 1_792_382_400,
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (request, init) => {
      expect(String(request)).toBe("/api/v1/admin/users/user%2F1/content-restrictions");
      if (init?.method === "PUT") {
        expect(JSON.parse(String(init.body))).toEqual(input);
        expect((init.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(JSON.stringify({ policy }), { status: 200 });
      }
      return new Response(JSON.stringify({ policy: null }), { status: 200 });
    });
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserContentRestrictions("user/1")).resolves.toEqual({ policy: null });
      await expect(client.updateAdminUserContentRestrictions("user/1", input)).resolves.toEqual({ policy });
      expect(fetchMock).toHaveBeenCalledTimes(2);
    } finally {
      cookie.restore();
    }
  });

  it("reads and replaces explicit admin library access modes", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      expect(String(input)).toBe("/api/v1/admin/users/user-1/libraries");
      if (init?.method === "PUT") {
        expect(JSON.parse(String(init.body))).toEqual({
          libraryAccessMode: "NONE",
          libraryIds: [],
        });
        expect((init.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(JSON.stringify({
          userId: "user-1",
          libraryAccessMode: "NONE",
          libraryIds: [],
        }), { status: 200 });
      }
      expect(init?.method).toBeUndefined();
      return new Response(JSON.stringify({
        libraryAccessMode: "SELECTED",
        libraryIds: ["library-1"],
      }), { status: 200 });
    });
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserLibraryAccess("user-1")).resolves.toEqual({
        libraryAccessMode: "SELECTED",
        libraryIds: ["library-1"],
      });
      await expect(client.updateAdminUserLibraryAccess("user-1", {
        libraryAccessMode: "NONE",
        libraryIds: [],
      })).resolves.toEqual({
        userId: "user-1",
        libraryAccessMode: "NONE",
        libraryIds: [],
      });
      expect(fetchMock).toHaveBeenCalledTimes(2);
    } finally {
      cookie.restore();
    }
  });

  it("aborts each homepage section request at its 15-second deadline", async () => {
    vi.useFakeTimers();
    let requestSignal: AbortSignal | undefined;
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation((_input, init) =>
      new Promise((_resolve, reject) => {
        requestSignal = init?.signal as AbortSignal | undefined;
        requestSignal?.addEventListener("abort", () => {
          reject(new DOMException("The request was aborted", "AbortError"));
        }, { once: true });
      }),
    );

    try {
      const client = new LuxApiClient();
      const requests = [
        ["/api/v1/home/carousel", () => client.homeCarousel()],
        ["/api/v1/libraries", () => client.homeLibraries()],
        ["/api/v1/continue-watching?page=1&pageSize=10", () => client.homeContinueWatching()],
        ["/api/v1/libraries/library-1/latest", () => client.homeLibraryLatest("library-1")],
        [
          "/api/v1/home/libraries/latest?libraryId=library-1&libraryId=library-2",
          () => client.homeLibrariesLatest(["library-1", "library-2"]),
        ],
      ] as const;
      for (const [, run] of requests) {
        requestSignal = undefined;
        const request = run();
        const rejection = request.then(
          () => undefined,
          (error: unknown) => error,
        );
        await vi.advanceTimersByTimeAsync(15_000);

        expect(requestSignal?.aborted).toBe(true);
        await expect(rejection).resolves.toMatchObject({ message: "首页请求超时，请重试" });
      }
      expect(fetchMock.mock.calls.map(([path]) => path)).toEqual(requests.map(([path]) => path));
    } finally {
      vi.useRealTimers();
    }
  });

  it("requests and decodes latest items for multiple home libraries", async () => {
    const responseBody = {
      libraries: [
        { libraryId: "library-2", items: [{ id: "item-2", title: "Second" }] },
        { libraryId: "library-1", items: [{ id: "item-1", title: "First" }] },
      ],
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(responseBody), { status: 200 }),
    );

    const response = await new LuxApiClient().homeLibrariesLatest([
      "library-1",
      "library-2",
    ]);

    expect(response).toEqual(responseBody);
    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/home/libraries/latest?libraryId=library-1&libraryId=library-2",
    );
  });

  it("aborts the batched home library request when its caller cancels", async () => {
    const controller = new AbortController();
    let requestSignal: AbortSignal | undefined;
    vi.spyOn(globalThis, "fetch").mockImplementation((_input, init) =>
      new Promise((_resolve, reject) => {
        requestSignal = init?.signal as AbortSignal | undefined;
        requestSignal?.addEventListener("abort", () => {
          reject(new DOMException("The request was aborted", "AbortError"));
        }, { once: true });
      }),
    );

    const request = new LuxApiClient().homeLibrariesLatest(
      ["library-1", "library-2"],
      controller.signal,
    );
    controller.abort();

    expect(requestSignal?.aborted).toBe(true);
    await expect(request).rejects.toMatchObject({ name: "AbortError" });
  });

  it("decodes chapters scoped to each Lux media source", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        id: "item-1",
        mediaSources: [{
          id: "source-1",
          chapters: [{
            startPositionTicks: 10_000_000,
            name: null,
            markerType: "INTRO_START",
            chapterIndex: 0,
          }],
        }],
      }), { status: 200 }),
    );

    const item = await new LuxApiClient().item("item/1");

    expect(item.mediaSources?.[0]?.chapters).toEqual([{
      startPositionTicks: 10_000_000,
      name: null,
      markerType: "INTRO_START",
      chapterIndex: 0,
    }]);
    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/items/item%2F1");
  });

  it("requests paginated actor search and person works through the Lux API", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0, page: 2, pageSize: 12 }), { status: 200 }),
    );
    const client = new LuxApiClient();

    await client.searchPeople("周星驰", 2);
    await client.personItems("person/42", 3);

    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/people?q=%E5%91%A8%E6%98%9F%E9%A9%B0&page=2&pageSize=12");
    expect(fetchMock.mock.calls[1]?.[0]).toBe("/api/v1/people/person%2F42/items?page=3&pageSize=24");
  });

  it("uploads an avatar as an image body instead of JSON", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ avatarUrl: "/api/v1/auth/avatar" }), { status: 200 }),
    );
    const file = new File(["avatar"], "avatar.png", { type: "image/png" });

    await expect(new LuxApiClient().uploadAvatar(file)).resolves.toEqual({
      avatarUrl: "/api/v1/auth/avatar",
    });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/auth/avatar");
    expect(options?.method).toBe("PUT");
    expect(options?.body).toBe(file);
    expect((options?.headers as Headers).get("Content-Type")).toBe("image/png");
  });

  it("uploads a plugin image field as a raw image body", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        assetId: `sha256:${"a".repeat(64)}`,
        contentType: "image/webp",
        configured: true,
      }), { status: 200 }),
    );
    const file = new File(["image-bytes"], "background.webp", { type: "image/webp" });

    await expect(
      new LuxApiClient().uploadAdminPluginConfigImage("org.lux.login-background", "customImage", file),
    ).resolves.toMatchObject({ contentType: "image/webp", configured: true });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/plugins/org.lux.login-background/config/image/customImage");
    expect(options?.method).toBe("PUT");
    expect(options?.body).toBe(file);
    expect((options?.headers as Headers).get("Content-Type")).toBe("image/webp");
  });

  it("uses separate PATCH and DELETE contracts for admin user actions", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({ user: {} }), { status: 200 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    const client = new LuxApiClient();

    await client.disableAdminUser("user/1");
    await client.deleteAdminUser("user/1");

    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/admin/users/user%2F1");
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBe("PATCH");
    expect(fetchMock.mock.calls[0]?.[1]?.body).toBe(JSON.stringify({ isDisabled: true }));
    expect(fetchMock.mock.calls[1]?.[0]).toBe("/api/v1/admin/users/user%2F1");
    expect(fetchMock.mock.calls[1]?.[1]?.method).toBe("DELETE");
  });

  it("uses paginated admin user Web session and CSRF-protected revoke contracts", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        sessions: [{
          id: "session-1",
          createdAt: 10,
          updatedAt: 20,
          expiresAt: 30,
          lastSeenAt: 15,
          isCurrent: false,
        }],
        page: 2,
        pageSize: 10,
        totalCount: 11,
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserWebSessions("user/1", 2, 10)).resolves.toMatchObject({
        page: 2,
        pageSize: 10,
        totalCount: 11,
        sessions: [{ id: "session-1", isCurrent: false }],
      });
      await expect(client.revokeAdminUserWebSession("user/1", "session/1")).resolves.toBeUndefined();

      expect(fetchMock.mock.calls[0]?.[0]).toBe(
        "/api/v1/admin/users/user%2F1/sessions?page=2&pageSize=10",
      );
      expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
      expect(fetchMock.mock.calls[1]?.[0]).toBe(
        "/api/v1/admin/users/user%2F1/sessions/session%2F1",
      );
      expect(fetchMock.mock.calls[1]?.[1]?.method).toBe("DELETE");
      expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("uses paginated admin user Emby session and CSRF-protected revoke contracts", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        sessions: [{
          id: "credential-1",
          deviceId: "device-1",
          deviceName: "Living Room",
          deviceType: "TV",
          clientName: "Infuse",
          clientVersion: "8.1",
          createdAt: 10,
          updatedAt: 20,
          lastSeenAt: null,
        }],
        page: 2,
        pageSize: 10,
        totalCount: 11,
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ revokedCount: 3 }), { status: 200 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserEmbySessions("user/1", 2, 10)).resolves.toMatchObject({
        page: 2,
        pageSize: 10,
        totalCount: 11,
        sessions: [{ id: "credential-1", deviceId: "device-1", lastSeenAt: null }],
      });
      await expect(client.revokeAdminUserEmbySession("user/1", "credential/1")).resolves.toBeUndefined();
      await expect(client.revokeAllAdminUserEmbySessions("user/1")).resolves.toEqual({ revokedCount: 3 });

      expect(fetchMock.mock.calls[0]?.[0]).toBe(
        "/api/v1/admin/users/user%2F1/emby-sessions?page=2&pageSize=10",
      );
      expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
      expect(fetchMock.mock.calls[1]?.[0]).toBe(
        "/api/v1/admin/users/user%2F1/emby-sessions/credential%2F1",
      );
      expect(fetchMock.mock.calls[1]?.[1]?.method).toBe("DELETE");
      expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      expect(fetchMock.mock.calls[2]?.[0]).toBe("/api/v1/admin/users/user%2F1/emby-sessions");
      expect(fetchMock.mock.calls[2]?.[1]?.method).toBe("DELETE");
      expect((fetchMock.mock.calls[2]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("reads paginated admin user activity with encoded filters", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        events: [{
          id: "event-1",
          userId: "user-1",
          actorUserId: "user-1",
          eventType: "AUTH_LOGIN",
          targetType: null,
          targetId: null,
          metadata: { remoteIp: "192.0.2.1" },
          occurredAt: 1_500,
        }],
        page: 2,
        pageSize: 10,
        totalCount: 11,
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ events: [], page: 1, pageSize: 20, totalCount: 0 }), { status: 200 }));
    const client = new LuxApiClient();

    await expect(client.adminUserActivity("user /1", {
      page: 2,
      pageSize: 10,
      eventType: "AUTH LOGIN",
      from: 1_000,
      to: 2_000,
    })).resolves.toMatchObject({
      events: [{ id: "event-1", eventType: "AUTH_LOGIN", metadata: { remoteIp: "192.0.2.1" } }],
      page: 2,
      pageSize: 10,
      totalCount: 11,
    });
    await expect(client.adminUserActivity("user-2")).resolves.toMatchObject({ page: 1, pageSize: 20 });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/admin/users/user%20%2F1/activity?page=2&pageSize=10&eventType=AUTH+LOGIN&from=1000&to=2000",
    );
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
    expect(fetchMock.mock.calls[1]?.[0]).toBe("/api/v1/admin/users/user-2/activity?page=1&pageSize=20");
    expect(fetchMock.mock.calls[1]?.[1]?.method).toBeUndefined();
  });

  it("uses paginated admin user playback and CSRF-protected stop contracts", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        sessions: [{
          id: "playback-1",
          userId: "user-1",
          userName: "Viewer",
          itemId: "item-1",
          title: "Example Movie",
          itemType: "MOVIE",
          posterAvailable: true,
          positionTicks: 100,
          durationTicks: 1000,
          state: "PLAYING",
          isPaused: false,
          lastEventAt: 1_500,
          client: "Lux Web",
          clientVersion: "1.0",
          deviceName: "Living Room",
          deviceType: "Browser",
          remoteIp: "192.0.2.1",
          playbackPlan: "SERVER_HLS",
          canStop: true,
        }],
        page: 3,
        pageSize: 10,
        totalCount: 21,
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ sessions: [], page: 1, pageSize: 20, totalCount: 0 }), { status: 200 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserPlaybackSessions("user /1", 3, 10)).resolves.toMatchObject({
        sessions: [{ id: "playback-1", deviceName: "Living Room", remoteIp: "192.0.2.1", canStop: true }],
        page: 3,
        pageSize: 10,
        totalCount: 21,
      });
      await expect(client.adminUserPlaybackSessions("user-2")).resolves.toMatchObject({
        page: 1,
        pageSize: 20,
        totalCount: 0,
      });
      await expect(client.stopAdminUserPlaybackSession("user /1", "playback/1")).resolves.toBeUndefined();

      expect(fetchMock.mock.calls[0]?.[0]).toBe(
        "/api/v1/admin/users/user%20%2F1/playback-sessions?page=3&pageSize=10",
      );
      expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
      expect(fetchMock.mock.calls[1]?.[0]).toBe(
        "/api/v1/admin/users/user-2/playback-sessions?page=1&pageSize=20",
      );
      expect(fetchMock.mock.calls[1]?.[1]?.method).toBeUndefined();
      expect(fetchMock.mock.calls[2]?.[0]).toBe(
        "/api/v1/admin/users/user%20%2F1/playback-sessions/playback%2F1",
      );
      expect(fetchMock.mock.calls[2]?.[1]?.method).toBe("DELETE");
      expect((fetchMock.mock.calls[2]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("lists admin user devices with paginated safe summary contracts", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify({
        devices: [{
          deviceId: "device-1",
          hasActiveLogin: true,
          deviceName: "Living Room",
          deviceType: "EMBY",
          clientName: "Infuse",
          clientVersion: "1.2.3",
          firstSeenAt: 100,
          lastSeenAt: 200,
          lastRemoteIp: "192.0.2.10",
        }],
        page: 2,
        pageSize: 5,
        totalCount: 6,
      }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({
        devices: [],
        page: 1,
        pageSize: 20,
        totalCount: 0,
      }), { status: 200 }));

    const client = new LuxApiClient();
    await expect(client.adminUserDevices("user /1", 2, 5)).resolves.toMatchObject({
      devices: [{ deviceId: "device-1", hasActiveLogin: true, clientName: "Infuse", lastSeenAt: 200 }],
      page: 2,
      pageSize: 5,
      totalCount: 6,
    });
    await expect(client.adminUserDevices("user-2")).resolves.toMatchObject({
      devices: [],
      page: 1,
      pageSize: 20,
      totalCount: 0,
    });
    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/admin/users/user%20%2F1/devices?page=2&pageSize=5",
    );
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBeUndefined();
    expect(fetchMock.mock.calls[1]?.[0]).toBe(
      "/api/v1/admin/users/user-2/devices?page=1&pageSize=20",
    );
    expect(fetchMock.mock.calls[1]?.[1]?.method).toBeUndefined();
  });

  it("applies an admin user permission preset with the CSRF-protected empty response contract", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(
        new LuxApiClient().applyAdminUserPermissionPreset("user/1", "preset-1"),
      ).resolves.toBeUndefined();

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/user%2F1/permission-preset");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify({ presetId: "preset-1" }));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("batch-applies admin permission preset and returns per-user results", async () => {
    const batchResult = {
      preset: { id: "preset-1", name: "家庭用户", version: 3 },
      results: [
        { userId: "user-1", success: true, errorCode: null },
        { userId: "user-2", success: false, errorCode: "LAST_MANAGER" },
      ],
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(batchResult), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(
        new LuxApiClient().applyAdminUserPermissionPresetBatch(["user-1", "user-2"], "preset/1"),
      ).resolves.toEqual(batchResult);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/batch/permission-preset");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify({ userIds: ["user-1", "user-2"], presetId: "preset/1" }));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("updates admin user status in a batch with the CSRF-protected per-user result contract", async () => {
    const statusResult = {
      isDisabled: true,
      results: [
        { userId: "user-1", success: true, errorCode: null },
        { userId: "bad-id", success: false, errorCode: "INVALID_USER_ID" },
        { userId: "missing-user", success: false, errorCode: "USER_NOT_FOUND" },
        { userId: "last-admin", success: false, errorCode: "LAST_MANAGER" },
        { userId: "storage-failure", success: false, errorCode: "STORAGE_UNAVAILABLE" },
      ],
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(statusResult), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(
        new LuxApiClient().updateAdminUserStatusBatch(["user-1", "user-2"], true),
      ).resolves.toEqual(statusResult);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/batch/status");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify({ userIds: ["user-1", "user-2"], isDisabled: true }));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("previews selected admin account preference groups with source and target versions", async () => {
    const request = {
      sourceUserId: "source-1",
      targetUserIds: ["user-1", "user-2"],
      groups: { appearance: true, home: false, playback: true, libraryOrder: true },
    };
    const preview = {
      sourceUserId: "source-1",
      sourceVersion: 4,
      sourceSnapshot: {
        appearance: { theme: "dark", accentColor: "berry" },
        playback: {
          audioLanguage: "Japanese",
          subtitleLanguage: "English",
          autoPlayNextEpisode: false,
          playedPercent: 80,
        },
        libraryOrder: ["movies", "series"],
      },
      targets: [
        { userId: "user-1", expectedVersion: 2, libraryOrder: ["movies"] },
        { userId: "user-2", expectedVersion: 0, libraryOrder: ["movies", "series"] },
      ],
      groups: request.groups,
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(preview), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(new LuxApiClient().previewAdminAccountPreferencesCopy(request)).resolves.toEqual(preview);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/account-preferences/copy/preview");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify(request));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("applies the reviewed admin account preference copy and returns per-target results", async () => {
    const request = {
      sourceUserId: "source-1",
      sourceExpectedVersion: 4,
      targets: [{ userId: "user-1", expectedVersion: 2 }],
      groups: { appearance: true, home: false, playback: false, libraryOrder: true },
    };
    const result = {
      sourceUserId: "source-1",
      sourceVersion: 4,
      results: [
        { userId: "user-1", success: true, errorCode: null },
        { userId: "user-2", success: false, errorCode: "VERSION_CONFLICT" },
      ],
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(result), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(new LuxApiClient().copyAdminAccountPreferences(request)).resolves.toEqual(result);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/account-preferences/copy");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify(request));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("previews admin user permission copy with selected groups and opaque versions", async () => {
    const request = {
      sourceUserId: "source-1",
      targetUserIds: ["user-1", "user-2"],
      groups: { library: true, content: true, playback: false },
    };
    const preview = {
      sourceUserId: "source-1",
      sourceVersion: "a".repeat(64),
      sourceSnapshot: {
        library: { accessMode: "SELECTED", libraryIds: ["library-1"] },
        content: null,
      },
      targets: [
        { userId: "user-1", expectedVersion: "b".repeat(64) },
        { userId: "user-2", expectedVersion: "c".repeat(64) },
      ],
      groups: request.groups,
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(preview), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(new LuxApiClient().previewAdminUserPermissionCopy(request)).resolves.toEqual(preview);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/permission-copy/preview");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify(request));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("applies reviewed admin user permission copy and returns per-target outcomes", async () => {
    const request = {
      sourceUserId: "source-1",
      sourceVersion: "a".repeat(64),
      targets: [
        { userId: "user-1", expectedVersion: "b".repeat(64) },
        { userId: "user-2", expectedVersion: "c".repeat(64) },
      ],
      groups: { library: false, content: false, playback: true },
    };
    const result = {
      sourceUserId: "source-1",
      sourceVersion: request.sourceVersion,
      results: [
        { userId: "user-1", success: true, errorCode: null },
        { userId: "user-2", success: false, errorCode: "VERSION_CONFLICT" },
      ],
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(result), { status: 200 }),
    );
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(new LuxApiClient().copyAdminUserPermissionGroups(request)).resolves.toEqual(result);

      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/admin/users/permission-copy");
      expect(options?.method).toBe("POST");
      expect(options?.body).toBe(JSON.stringify(request));
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });

  it("uses the session-only password change contract", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));

    await new LuxApiClient().updatePassword({
      currentPassword: "old password",
      newPassword: "new password",
    });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/auth/password");
    expect(options?.method).toBe("PATCH");
    expect(options?.body).toBe(JSON.stringify({
      currentPassword: "old password",
      newPassword: "new password",
    }));
  });

  it("checks and selects the configured database backend with backend snake_case ssl_mode", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      expect(path).toMatch(/\/api\/v1\/setup\/database/);
      expect(init?.method).toBe("POST");
      const body = JSON.parse(String(init?.body));
      expect(body).toMatchObject({
        backend: "POSTGRESQL",
        host: "127.0.0.1",
        port: 5432,
        database: "lux",
        username: "lux",
        ssl_mode: "disable",
      });
      expect(body.sslMode).toBeUndefined();
      return path.endsWith("/test")
        ? new Response(JSON.stringify({ ok: true, backend: "POSTGRES" }), { status: 200 })
        : new Response(JSON.stringify({ selected: true, backend: "POSTGRES", restartRequired: true }), { status: 200 });
    });

    const input = {
      backend: "POSTGRESQL" as const,
      host: "127.0.0.1",
      port: 5432,
      database: "lux",
      username: "lux",
      password: "test-only-password",
      sslMode: "disable" as const,
    };
    await expect(new LuxApiClient().testDatabase(input)).resolves.toMatchObject({ ok: true });
    await expect(new LuxApiClient().selectDatabase(input)).resolves.toMatchObject({ restartRequired: true });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("serializes firstLibrary as nested object on setup complete and omits it when blank", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async () => (
      new Response(JSON.stringify({ user: { id: "admin", usernameNormalized: "admin" } }), { status: 201 })
    ));

    await new LuxApiClient().setup({
      username: "admin",
      displayName: "Admin",
      password: "correct password",
      libraryName: "电影库",
      libraryKind: "MOVIE",
      libraryRoot: "/media/movies",
    });
    expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toEqual({
      username: "admin",
      displayName: "Admin",
      password: "correct password",
      firstLibrary: {
        name: "电影库",
        kind: "MOVIE",
        rootPath: "/media/movies",
      },
    });

    await new LuxApiClient().setup({
      username: "admin",
      password: "correct password",
      libraryName: "   ",
      libraryKind: "MIXED",
      libraryRoot: "",
    });
    expect(JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body))).toEqual({
      username: "admin",
      password: "correct password",
    });
  });

  it("requests a Lux process restart after database setup", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ restarting: true }), { status: 202 }),
    );

    await expect(new LuxApiClient().restartSetupDatabase()).resolves.toEqual({ restarting: true });

    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/setup/database/restart",
      expect.objectContaining({ method: "POST", credentials: "same-origin" }),
    );
  });

  it("turns the Lux error envelope into a typed error", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(
        JSON.stringify({
          error: {
            code: "AUTHENTICATION_REQUIRED",
            message: "需要登录",
            requestId: "request-1",
          },
        }),
        { status: 401, headers: { "Content-Type": "application/json" } },
      ),
    );

    await expect(new LuxApiClient().me()).rejects.toMatchObject({
      name: "ApiError",
      code: "AUTHENTICATION_REQUIRED",
      requestId: "request-1",
    } satisfies Partial<ApiError>);
  });

  it("reads and updates versioned account preferences with CSRF", async () => {
    const defaults = {
      theme: "dark",
      accentColor: "silver",
      showMediaLibraries: true,
      showContinueWatching: true,
      audioLanguage: "原始音轨",
      subtitleLanguage: "简体中文",
      autoPlayNextEpisode: true,
      libraryOrder: [],
      playedPercent: 95,
      version: 0,
      updatedAt: null,
    };
    const input = {
      expectedVersion: 0,
      theme: "light" as const,
      accentColor: "berry" as const,
      showMediaLibraries: false,
      showContinueWatching: true,
      audioLanguage: "日本語",
      subtitleLanguage: "关闭",
      autoPlayNextEpisode: false,
      libraryOrder: [],
      playedPercent: 95,
    };
    const saved = { ...input, version: 1, updatedAt: 1_792_382_400 };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (request, init) => {
      expect(String(request)).toBe("/api/v1/auth/account-preferences");
      if (!init?.method) return new Response(JSON.stringify(defaults), { status: 200 });

      expect(init.method).toBe("PATCH");
      expect(JSON.parse(String(init.body))).toEqual(input);
      return new Response(JSON.stringify(saved), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.accountPreferences()).resolves.toEqual(defaults);
    await expect(client.updateAccountPreferences(input)).resolves.toEqual(saved);
    expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("reads and updates the current user's playback threshold", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (!init?.method) {
        return new Response(JSON.stringify({ playedPercent: 95, preferencesVersion: 0 }), { status: 200 });
      }
      expect(String(input)).toBe("/api/v1/auth/settings");
      expect(init.method).toBe("PATCH");
      expect(JSON.parse(String(init.body))).toEqual({ playedPercent: 80, expectedVersion: 0 });
      return new Response(JSON.stringify({ playedPercent: 80, preferencesVersion: 1 }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.userSettings()).resolves.toEqual({ playedPercent: 95, preferencesVersion: 0 });
    await expect(client.updateUserSettings({ playedPercent: 80, expectedVersion: 0 })).resolves.toEqual({
      playedPercent: 80,
      preferencesVersion: 1,
    });
    expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("reads and updates the current user's library order", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (!init?.method) {
        return new Response(JSON.stringify({ libraryOrder: ["movies", "series"], preferencesVersion: 3 }), { status: 200 });
      }
      expect(String(input)).toBe("/api/v1/auth/library-order");
      expect(init.method).toBe("PATCH");
      expect(JSON.parse(String(init.body))).toEqual({ libraryOrder: ["series", "movies"], expectedVersion: 3 });
      return new Response(JSON.stringify({ libraryOrder: ["series", "movies"], preferencesVersion: 4 }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.libraryOrder()).resolves.toEqual({ libraryOrder: ["movies", "series"], preferencesVersion: 3 });
    await expect(client.updateLibraryOrder({ libraryOrder: ["series", "movies"], expectedVersion: 3 })).resolves.toEqual({
      libraryOrder: ["series", "movies"],
      preferencesVersion: 4,
    });
    expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("filters library browse requests by the requested root item type", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().libraryItems("series-library", 1, "SERIES");

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/libraries/series-library/items?page=1&pageSize=24&itemType=SERIES",
    );
  });

  it("requests paged collection details", async () => {
    const responseBody = {
      collection: { id: "collection-1", title: "飞驰人生", itemType: "BOX_SET" },
      items: [],
      page: 2,
      pageSize: 12,
      total: 30,
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify(responseBody), { status: 200 }),
    );

    await expect(new LuxApiClient().collection("collection/1", 2, 12)).resolves.toEqual(responseBody);
    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/collections/collection%2F1?page=2&pageSize=12");
  });

  it("saves the selected accessible collection copy and version with CSRF", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await new LuxApiClient().setCollectionSourcePreference("collection-1", "work-1", {
      sourceItemId: "movie-1",
      mediaSourceId: "version-1",
    });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/collections/collection-1/items/work-1/source");
    expect(options?.method).toBe("PUT");
    expect(JSON.parse(String(options?.body))).toEqual({ sourceItemId: "movie-1", mediaSourceId: "version-1" });
    expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("sends the selected HomeVideos parent folder to the server", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().libraryItems("home-videos", 1, undefined, {
      parentId: "folder-trips",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/libraries/home-videos/items?page=1&pageSize=24&parentId=folder-trips",
    );
  });

  it("sends the selected library sort and order to the server", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().libraryItems("movie-library", 1, "MOVIE", {
      sortBy: "CommunityRating",
      sortOrder: "Descending",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/libraries/movie-library/items?page=1&pageSize=24&itemType=MOVIE&sortBy=CommunityRating&sortOrder=Descending",
    );
  });

  it("requests the card projection for library grids", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().libraryItems("movie-library", 2, "MOVIE", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/libraries/movie-library/items?page=2&pageSize=24&itemType=MOVIE&sortBy=Name&sortOrder=Ascending&fields=card",
    );
  });

  it("requests only metadata items that still need confirmation", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().libraryItems("movie-library", 1, "MOVIE", {
      metadataStatus: "PENDING",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/libraries/movie-library/items?page=1&pageSize=24&itemType=MOVIE&metadataStatus=PENDING",
    );
  });

  it("confirms selected pending metadata items in one admin request", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ confirmedCount: 2, failedCount: 0, failedItemIds: [] }), { status: 200 }),
    );

    await expect(new LuxApiClient().confirmAdminMetadata(["movie-1", "movie-2"])).resolves.toEqual({
      confirmedCount: 2,
      failedCount: 0,
      failedItemIds: [],
    });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/metadata/confirm");
    expect(options?.method).toBe("POST");
    expect(JSON.parse(String(options?.body))).toEqual({ itemIds: ["movie-1", "movie-2"] });
  });

  it("requests the children for a series or a selected season", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 }),
    );

    await new LuxApiClient().children("series-1", {
      itemType: "EPISODE",
      seasonId: "season-1",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/items/series-1/children?page=1&pageSize=100&itemType=EPISODE&seasonId=season-1",
    );
  });

  it("requests a later page of children when specified", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], total: 101, page: 2, pageSize: 100 }), { status: 200 }),
    );

    await new LuxApiClient().children("series-1", {
      itemType: "EPISODE",
      seasonId: "season-1",
      page: 2,
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/items/series-1/children?page=2&pageSize=100&itemType=EPISODE&seasonId=season-1",
    );
  });

  it("reports a Web playback state with the shared progress endpoint", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await new LuxApiClient().progress(
      "movie-1",
      1_200_000_000,
      7_200_000_000,
      "PAUSED",
      true,
    );

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/items/movie-1/progress");
    expect(options?.method).toBe("POST");
    expect(options?.keepalive).toBe(true);
    expect(JSON.parse(String(options?.body))).toEqual({
      positionTicks: 1_200_000_000,
      durationTicks: 7_200_000_000,
      state: "PAUSED",
    });
    expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("updates favorite and played state through the Lux item endpoints", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await new LuxApiClient().setFavorite("movie-1", true);
    await new LuxApiClient().setPlayed("movie-1", false);

    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/items/movie-1/favorite");
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBe("PUT");
    expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toEqual({ favorite: true });
    expect(fetchMock.mock.calls[1]?.[0]).toBe("/api/v1/items/movie-1/played");
    expect(JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body))).toEqual({ played: false });
    expect((fetchMock.mock.calls[1]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("updates favorite state through the Lux person endpoint", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(null, { status: 204 }),
    );
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await new LuxApiClient().setPersonFavorite("person-1", true);

    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/people/person-1/favorite");
    expect(fetchMock.mock.calls[0]?.[1]?.method).toBe("PUT");
    expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toEqual({ favorite: true });
    expect((fetchMock.mock.calls[0]?.[1]?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
  });

  it("lists the current user's favorites with a bounded page", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ items: [], page: 2, pageSize: 24, total: 0 }), { status: 200 }),
    );

    await expect(new LuxApiClient().favorites(2)).resolves.toEqual({
      items: [],
      page: 2,
      pageSize: 24,
      total: 0,
    });
    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/v1/favorites?page=2&pageSize=24");
  });

  it("supports administrator candidate search and selection for identification", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/items/item-1/identify/candidates?page=1&pageSize=50") {
        return new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 });
      }
      if (path === "/api/v1/admin/items/item-1/identify/candidates") {
        expect(init?.method).toBe("POST");
        expect(JSON.parse(String(init?.body))).toEqual({ query: "Example Movie", year: 2020 });
        return new Response(JSON.stringify({ items: [{ id: "candidate-1" }], total: 1 }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/items/item-1/identify/candidates/candidate-1/select");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body))).toEqual({ mode: "fillMissing" });
      return new Response(JSON.stringify({ status: "ONLINE_CONFIRMED" }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminItemCandidates("item-1")).resolves.toEqual({ items: [], total: 0 });
    await expect(client.searchAdminItemCandidates("item-1", "Example Movie", 2020)).resolves.toEqual({
      items: [{ id: "candidate-1" }],
      total: 1,
    });
    await expect(client.selectAdminMetadata("item-1", "candidate-1", "fillMissing")).resolves.toEqual({
      status: "ONLINE_CONFIRMED",
    });
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("locks or unlocks every editable metadata field without changing its values", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/items/item-1/metadata" && !init?.method) {
        return new Response(JSON.stringify({
          title: "标题",
          originalTitle: "Original",
          overview: "简介",
          productionYear: 2020,
          lockedFields: ["title"],
        }), { status: 200 });
      }
      expect(path).toBe("/api/v1/items/item-1/metadata");
      expect(init?.method).toBe("PATCH");
      expect(JSON.parse(String(init?.body))).toEqual({
        title: "标题",
        originalTitle: "Original",
        overview: "简介",
        productionYear: 2020,
        lockedFields: ["title", "originalTitle", "overview", "productionYear"],
      });
      return new Response(JSON.stringify({ title: "标题", lockedFields: ["title", "originalTitle", "overview", "productionYear"] }), { status: 200 });
    });

    await expect(new LuxApiClient().setItemMetadataLock("item-1", true)).resolves.toMatchObject({
      lockedFields: ["title", "originalTitle", "overview", "productionYear"],
    });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("starts item metadata refresh with the requested mode and library scan jobs through the admin API", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      expect(init?.method).toBe("POST");
      if (path === "/api/v1/admin/items/item-1/metadata/refresh") {
        const body = JSON.parse(String(init?.body)) as { mode: string };
        return new Response(JSON.stringify({ mode: body.mode, totalCount: 1, job: { id: "metadata-job-1" } }), { status: 202 });
      }
      expect(path).toBe("/api/v1/admin/items/item-1/scan");
      return new Response(JSON.stringify({ job: { id: "scan-job-1" } }), { status: 202 });
    });

    const client = new LuxApiClient();
    await expect(client.startItemMetadataRefresh("item-1", "FILL_MISSING")).resolves.toEqual({ mode: "FILL_MISSING", totalCount: 1, job: { id: "metadata-job-1" } });
    await expect(client.startItemMetadataRefresh("item-1", "FULL_REFRESH")).resolves.toEqual({ mode: "FULL_REFRESH", totalCount: 1, job: { id: "metadata-job-1" } });
    await expect(client.startItemFolderScan("item-1")).resolves.toEqual({ job: { id: "scan-job-1" } });
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(fetchMock.mock.calls.slice(0, 2).map(([, init]) => JSON.parse(String(init?.body))))
      .toEqual([{ mode: "FILL_MISSING" }, { mode: "FULL_REFRESH" }]);
  });

  it("starts a whole-library metadata reidentification batch", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        totalCount: 125,
        job: { id: "metadata-job-1", status: "QUEUED", mode: "FILL_MISSING", totalCount: 125, processedCount: 0, createdAt: 0 },
      }), { status: 202 }),
    );

    await expect(new LuxApiClient().startLibraryMetadataReidentify("library/1")).resolves.toMatchObject({
      totalCount: 125,
      job: { id: "metadata-job-1" },
    });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/libraries/library%2F1/reidentify");
    expect(options?.method).toBe("POST");
  });

  it("lists metadata jobs with a status filter", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ jobs: [{ id: "metadata-job-1", status: "RUNNING" }] }), { status: 200 }),
    );

    await expect(new LuxApiClient().adminMetadataReidentifyJobs("RUNNING")).resolves.toMatchObject({
      jobs: [{ id: "metadata-job-1", status: "RUNNING" }],
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/admin/metadata/reidentify?page=1&pageSize=50&status=RUNNING",
    );
  });

  it("asks for the pending count only when the caller opts in", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ jobs: [{ id: "metadata-job-1", pendingCount: null }] }), { status: 200 }),
    );

    await expect(
      new LuxApiClient().adminMetadataReidentifyJobs("RUNNING", { includePending: true }),
    ).resolves.toMatchObject({ jobs: [{ id: "metadata-job-1", pendingCount: null }] });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/admin/metadata/reidentify?page=1&pageSize=50&status=RUNNING&includePending=1",
    );
  });

  it("loads, cancels, and retries STRM probe jobs through the admin API", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/strm-probe-jobs?page=1&pageSize=50&status=RUNNING") {
        return new Response(JSON.stringify({ jobs: [{ id: "strm-job-1", status: "RUNNING", operationId: "operation-1", libraryId: "library-1", processedCount: 2, totalCount: 10 }] }), { status: 200 });
      }
      if (path === "/api/v1/admin/strm-probe-jobs/strm-job-1/cancel") {
        expect(init?.method).toBe("POST");
        return new Response(null, { status: 202 });
      }
      expect(path).toBe("/api/v1/admin/strm-probe-jobs/strm-job-1/retry");
      expect(init?.method).toBe("POST");
      return new Response(JSON.stringify({ job: { id: "strm-job-2", status: "PENDING", operationId: "operation-2", libraryId: "library-1", processedCount: 0, totalCount: 10 } }), { status: 202 });
    });

    const client = new LuxApiClient();
    await expect(client.adminStrmProbeJobs("RUNNING")).resolves.toMatchObject({
      jobs: [{ id: "strm-job-1", status: "RUNNING" }],
    });
    await expect(client.cancelStrmProbeJob("strm-job-1")).resolves.toBeUndefined();
    await expect(client.retryStrmProbeJob("strm-job-1")).resolves.toMatchObject({
      job: { id: "strm-job-2", status: "PENDING" },
    });
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("loads and controls chapter detection and danmaku jobs", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/libraries/library-1/chapter-detection") {
        expect(init?.method).toBe("POST");
        return new Response(JSON.stringify({ job: { id: "chapter-job-1", libraryId: "library-1", pluginId: "org.lux.chapter", status: "PENDING", processedCount: 0, totalCount: 3 } }), { status: 202 });
      }
      if (path === "/api/v1/admin/chapter-detection-jobs?page=1&pageSize=50&status=RUNNING") {
        return new Response(JSON.stringify({ jobs: [{ id: "chapter-job-1", libraryId: "library-1", pluginId: "org.lux.chapter", status: "RUNNING", processedCount: 1, totalCount: 3 }] }), { status: 200 });
      }
      if (path === "/api/v1/admin/chapter-detection-jobs/chapter-job-1/cancel") {
        expect(init?.method).toBe("POST");
        return new Response(null, { status: 202 });
      }
      if (path === "/api/v1/admin/chapter-detection-jobs/chapter-job-1/retry") {
        expect(init?.method).toBe("POST");
        return new Response(JSON.stringify({ job: { id: "chapter-job-2", libraryId: "library-1", pluginId: "org.lux.chapter", status: "PENDING", processedCount: 0, totalCount: 3 } }), { status: 202 });
      }
      if (path === "/api/v1/admin/danmaku/match-jobs?page=1&pageSize=50&status=FAILED") {
        return new Response(JSON.stringify({ jobs: [{ id: "danmaku-job-1", libraryId: "library-1", status: "FAILED", processedCount: 3, totalCount: 3 }] }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/danmaku/match-jobs/danmaku-job-1/retry");
      expect(init?.method).toBe("POST");
      return new Response(JSON.stringify({ job: { id: "danmaku-job-2", libraryId: "library-1", status: "PENDING", processedCount: 0, totalCount: 3 } }), { status: 202 });
    });

    const client = new LuxApiClient();
    await expect(client.startChapterDetection("library-1")).resolves.toMatchObject({ job: { id: "chapter-job-1" } });
    await expect(client.adminChapterDetectionJobs("RUNNING")).resolves.toMatchObject({ jobs: [{ id: "chapter-job-1" }] });
    await expect(client.cancelChapterDetection("chapter-job-1")).resolves.toBeUndefined();
    await expect(client.retryChapterDetection("chapter-job-1")).resolves.toMatchObject({ job: { id: "chapter-job-2" } });
    await expect(client.adminDanmakuMatchJobs("FAILED")).resolves.toMatchObject({ jobs: [{ id: "danmaku-job-1" }] });
    await expect(client.retryDanmakuMatch("danmaku-job-1")).resolves.toMatchObject({ job: { id: "danmaku-job-2" } });
    expect(fetchMock).toHaveBeenCalledTimes(6);
  });

  it("loads metadata job item details from the existing job detail endpoint", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        job: {
          id: "metadata-job-1",
          status: "FAILED",
          mode: "FILL_MISSING",
          processedCount: 1,
          totalCount: 1,
          createdAt: 1_700_000_000,
          items: [{
            jobId: "metadata-job-1",
            itemId: "movie-1",
            status: "FAILED",
            candidateCount: 0,
            error: "TMDB_UNAVAILABLE",
            updatedAt: 1_700_000_001,
          }],
        },
      }), { status: 200 }),
    );

    const result = await new LuxApiClient().adminMetadataReidentifyJob("metadata/job 1");

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/admin/metadata/reidentify/metadata%2Fjob%201",
    );
    expect(result.job.items?.[0]?.error).toBe("TMDB_UNAVAILABLE");
  });

  it("lists and updates scheduled task configurations with CSRF protection", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (!init?.method) {
        expect(path).toBe("/api/v1/admin/scheduled-tasks?page=1&pageSize=100");
        return new Response(JSON.stringify({ scheduledTasks: [], total: 0 }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/scheduled-tasks");
      expect(init.method).toBe("PUT");
      expect(JSON.parse(String(init.body))).toEqual({
        ownerType: "LIBRARY",
        ownerId: "library-1",
        taskType: "RECONCILIATION_SCAN",
        schedule: "0 * * * *",
        isEnabled: true,
      });
      expect((init.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ scheduledTask: { ownerId: "library-1" } }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminScheduledTasks()).resolves.toEqual({ scheduledTasks: [], total: 0 });
    await expect(client.updateAdminScheduledTask({
      ownerType: "LIBRARY",
      ownerId: "library-1",
      taskType: "RECONCILIATION_SCAN",
      schedule: "0 * * * *",
      isEnabled: true,
    })).resolves.toEqual({ scheduledTask: { ownerId: "library-1" } });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("manages grouped scheduled task plans with pagination and CSRF protection", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (!init?.method) {
        expect(path).toBe(
          "/api/v1/admin/scheduled-task-plans?page=2&pageSize=50&taskType=RECONCILIATION_SCAN&search=%E7%94%B5%E5%BD%B1",
        );
        return new Response(JSON.stringify({
          plans: [{ id: "plan-1", taskType: "RECONCILIATION_SCAN", libraries: [] }],
          total: 1,
          page: 2,
          pageSize: 50,
        }), { status: 200 });
      }
      if (init.method === "DELETE") {
        expect(path).toBe("/api/v1/admin/scheduled-task-plans/plan-1");
        expect((init.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(null, { status: 204 });
      }
      expect(path).toBe("/api/v1/admin/scheduled-task-plans/plan-1");
      expect(init.method).toBe("PATCH");
      expect(JSON.parse(String(init.body))).toEqual({
        name: "夜间校验",
        schedule: "0 2 * * *",
        isEnabled: true,
        libraryIds: ["library-1", "library-2"],
        resourceLimit: { scanConcurrency: 1 },
      });
      expect((init.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ plan: { id: "plan-1" } }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminScheduledTaskPlans(2, "RECONCILIATION_SCAN", "电影"))
      .resolves.toMatchObject({ total: 1 });
    await expect(client.updateAdminScheduledTaskPlan("plan-1", {
      name: "夜间校验",
      schedule: "0 2 * * *",
      isEnabled: true,
      libraryIds: ["library-1", "library-2"],
      resourceLimit: { scanConcurrency: 1 },
    })).resolves.toEqual({ plan: { id: "plan-1" } });
    await expect(client.deleteAdminScheduledTaskPlan("plan-1")).resolves.toBeUndefined();
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  it("downloads an administrator log archive with a bounded date query", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response("zip-bytes", {
        status: 200,
        headers: { "Content-Type": "application/zip" },
      }),
    );

    const archive = await new LuxApiClient().exportAdminLogs("2026-08-08", "2026-08-09");

    expect(await archive.text()).toBe("zip-bytes");
    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/logs/export?from=2026-08-08&to=2026-08-09");
    expect(options?.credentials).toBe("same-origin");
    expect((options?.headers as Headers).get("Accept")).toBe("application/zip");
  });

  it("downloads a single administrator log day as raw JSONL", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response('{"message":"current"}\n', {
        status: 200,
        headers: { "Content-Type": "application/x-ndjson" },
      }),
    );

    const daily = await new LuxApiClient().exportAdminLogs("2026-08-09", "2026-08-09");

    expect(await daily.text()).toContain('"message":"current"');
    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/logs/export?from=2026-08-09&to=2026-08-09");
    expect((options?.headers as Headers).get("Accept")).toBe("application/x-ndjson");
  });

  it("starts a whole-library metadata refresh with the selected mode", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        totalCount: 125,
        mode: "FULL_REFRESH",
        job: { id: "metadata-job-1", status: "QUEUED", mode: "FULL_REFRESH", totalCount: 125, processedCount: 0, createdAt: 0 },
      }), { status: 202 }),
    );

    await expect(new LuxApiClient().startLibraryMetadataRefresh("library/1", "FULL_REFRESH"))
      .resolves.toMatchObject({ mode: "FULL_REFRESH", totalCount: 125 });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/libraries/library%2F1/metadata/refresh");
    expect(options?.method).toBe("POST");
    expect(JSON.parse(String(options?.body))).toEqual({ mode: "FULL_REFRESH" });
  });

  it("queues a manual automatic library cover generation", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ status: "QUEUED", taskType: "AUTO_LIBRARY_COVER" }), { status: 202 }),
    );

    await expect(new LuxApiClient().runAutoLibraryCover("library/1"))
      .resolves.toEqual({ status: "QUEUED", taskType: "AUTO_LIBRARY_COVER" });

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/libraries/library%2F1/cover/auto");
    expect(options?.method).toBe("POST");
  });

  it("updates the editable flags of an indexed external subtitle", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      expect(String(input)).toBe("/api/v1/admin/items/item-1/subtitles/2");
      expect(init?.method).toBe("PATCH");
      expect(JSON.parse(String(init?.body))).toEqual({
        sourceId: "source-1",
        title: "简体中文",
        language: "zho",
        isDefault: true,
        isForced: false,
      });
      return new Response(JSON.stringify({
        sourceId: "source-1",
        streamIndex: 2,
        title: "简体中文",
        language: "zho",
        isDefault: true,
        isForced: false,
      }), { status: 200 });
    });

    await expect(new LuxApiClient().updateItemSubtitle("item-1", 2, {
      sourceId: "source-1",
      title: "简体中文",
      language: "zho",
      isDefault: true,
      isForced: false,
    })).resolves.toMatchObject({ streamIndex: 2, isDefault: true });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("deletes the selected media source through the admin API", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));

    await new LuxApiClient().deleteItem("item-1", "source-1");

    const [path, options] = fetchMock.mock.calls[0] ?? [];
    expect(path).toBe("/api/v1/admin/items/item-1?sourceId=source-1");
    expect(options?.method).toBe("DELETE");
  });

  it("exposes admin health and settings through the Lux API contract", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/health") {
        return new Response(JSON.stringify({ status: "ok" }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/settings");
      expect(init?.method).toBe("PATCH");
      expect(JSON.parse(String(init?.body))).toEqual({ resumePlayedPercent: 85 });
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ resumePlayedPercent: 85, resumeMinTicks: 120 }), {
        status: 200,
      });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminHealth()).resolves.toEqual({ status: "ok" });
    await expect(client.updateAdminSettings({ resumePlayedPercent: 85 })).resolves.toEqual({
      resumePlayedPercent: 85,
      resumeMinTicks: 120,
    });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("loads the dashboard aggregate and persists a server name", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/dashboard") {
        return new Response(JSON.stringify({ server: { name: "Lux", version: "0.2.7" }, health: {}, nowPlaying: [], activity: [] }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/settings");
      expect(init?.method).toBe("PATCH");
      expect(JSON.parse(String(init?.body))).toEqual({ serverName: "客厅 Lux" });
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ serverName: "客厅 Lux" }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminDashboard()).resolves.toMatchObject({
      server: { name: "Lux", version: "0.2.7" },
      nowPlaying: [],
      activity: [],
    });
    await expect(client.updateAdminSettings({ serverName: "客厅 Lux" })).resolves.toEqual({ serverName: "客厅 Lux" });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("tests the fixed network proxy targets with the configured CSRF token", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      expect(String(input)).toBe("/api/v1/admin/settings/network-proxy/test");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body))).toEqual({ networkProxyUrl: "http://192.168.1.2:7890" });
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ probes: [], egressIp: null, egressCountry: null }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await expect(new LuxApiClient().testAdminNetworkProxy("http://192.168.1.2:7890")).resolves.toMatchObject({
      probes: [],
      egressIp: null,
      egressCountry: null,
    });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("lists and manages global and user access blacklist rules through scoped APIs", async () => {
    const rule = {
      id: "rule/1",
      userId: null,
      ruleType: "CLIENT",
      matchValue: "test client",
      isEnabled: true,
      createdBy: "admin-1",
      createdAt: 1_700_000_000,
      updatedAt: 1_700_000_000,
    };
    const page = { rules: [rule], page: 2, pageSize: 25, totalCount: 26 };
    const expectedRequests = [
      ["GET", "/api/v1/admin/access-blacklist/global?page=2&pageSize=25"],
      ["POST", "/api/v1/admin/access-blacklist/global"],
      ["PATCH", "/api/v1/admin/access-blacklist/global/rule%2F1"],
      ["DELETE", "/api/v1/admin/access-blacklist/global/rule%2F1"],
      ["GET", "/api/v1/admin/users/user%2F1/access-blacklist?page=2&pageSize=25"],
      ["POST", "/api/v1/admin/users/user%2F1/access-blacklist"],
      ["PATCH", "/api/v1/admin/users/user%2F1/access-blacklist/rule%2F1"],
      ["DELETE", "/api/v1/admin/users/user%2F1/access-blacklist/rule%2F1"],
    ];
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const [method, path] = expectedRequests.shift() ?? [];
      expect(String(input)).toBe(path);
      expect(init?.method ?? "GET").toBe(method);
      if (method !== "GET") {
        expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      }
      if (method === "POST") {
        expect(JSON.parse(String(init?.body))).toEqual({
          ruleType: "CLIENT",
          matchValue: " Test Client ",
          isEnabled: true,
        });
      }
      if (method === "PATCH") {
        expect(JSON.parse(String(init?.body))).toEqual({ isEnabled: false });
        return new Response(JSON.stringify({ id: rule.id, isEnabled: false }), { status: 200 });
      }
      if (method === "DELETE") return new Response(null, { status: 204 });
      if (method === "POST") return new Response(JSON.stringify(rule), { status: 201 });
      return new Response(JSON.stringify(page), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminGlobalAccessBlacklistRules(2, 25)).resolves.toEqual(page);
    await client.createAdminGlobalAccessBlacklistRule({
      ruleType: "CLIENT",
      matchValue: " Test Client ",
      isEnabled: true,
    });
    await client.setAdminGlobalAccessBlacklistRuleEnabled(rule.id, false);
    await client.deleteAdminGlobalAccessBlacklistRule(rule.id);
    await expect(client.adminUserAccessBlacklistRules("user/1", 2, 25)).resolves.toEqual(page);
    await client.createAdminUserAccessBlacklistRule("user/1", {
      ruleType: "CLIENT",
      matchValue: " Test Client ",
      isEnabled: true,
    });
    await client.setAdminUserAccessBlacklistRuleEnabled("user/1", rule.id, false);
    await client.deleteAdminUserAccessBlacklistRule("user/1", rule.id);

    expect(expectedRequests).toEqual([]);
    expect(fetchMock).toHaveBeenCalledTimes(8);
  });

  it("exposes the paginated plugin catalog and installs a store plugin with CSRF", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/admin/plugins?page=1&pageSize=50") {
        return new Response(JSON.stringify({ plugins: [{ id: "tmdb", installed: false }] }), { status: 200 });
      }
      if (path === "/api/v1/admin/plugins/installed?page=1&pageSize=50") {
        return new Response(JSON.stringify({ plugins: [{ id: "tmdb", installed: true }] }), { status: 200 });
      }
      if (path === "/api/v1/admin/plugins/tmdb/install") {
        expect(init?.method).toBe("POST");
        expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(JSON.stringify({ plugin: { id: "tmdb", installed: true } }), { status: 201 });
      }
      if (path === "/api/v1/admin/plugins/tmdb/update") {
        expect(init?.method).toBe("POST");
        expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(JSON.stringify({ plugin: { id: "tmdb", installed: true } }), { status: 200 });
      }
      if (path === "/api/v1/admin/plugins/tmdb/enabled") {
        expect(init?.method).toBe("PATCH");
        expect(JSON.parse(String(init?.body))).toEqual({ enabled: false });
        expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(JSON.stringify({ plugin: { id: "tmdb", installed: true, enabled: false } }), { status: 200 });
      }
      if (path === "/api/v1/admin/plugins/tmdb" && init?.method === "DELETE") {
        expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
        return new Response(null, { status: 204 });
      }
      expect(path).toBe("/api/v1/admin/plugins/tmdb/config");
      expect(init?.method).toBe("PUT");
      expect(JSON.parse(String(init?.body))).toEqual({ apiKey: "custom-key" });
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify({ plugin: { id: "tmdb", installed: true, configSource: "CUSTOM" } }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.adminPlugins()).resolves.toEqual({ plugins: [{ id: "tmdb", installed: false }] });
    await expect(client.adminInstalledPlugins()).resolves.toEqual({ plugins: [{ id: "tmdb", installed: true }] });
    await expect(client.installAdminPlugin("tmdb")).resolves.toEqual({ plugin: { id: "tmdb", installed: true } });
    await expect(client.updateAdminPlugin("tmdb")).resolves.toEqual({ plugin: { id: "tmdb", installed: true } });
    await expect(client.updateAdminPluginEnabled("tmdb", false)).resolves.toEqual({ plugin: { id: "tmdb", installed: true, enabled: false } });
    await expect(client.uninstallAdminPlugin("tmdb")).resolves.toBeUndefined();
    await expect(client.updateAdminPluginConfig("tmdb", "custom-key")).resolves.toEqual({ plugin: { id: "tmdb", installed: true, configSource: "CUSTOM" } });
    expect(fetchMock).toHaveBeenCalledTimes(7);
  });

  it("updates multiple plugin store sources with CSRF", async () => {
    const result = {
      urls: ["https://example.com/lux/index.json", "https://plugins.example.com/index.json"],
      url: "https://example.com/lux/index.json",
      defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins",
    };
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (request, init) => {
      expect(String(request)).toBe("/api/v1/admin/plugin-store");
      expect(init?.method).toBe("PUT");
      expect(JSON.parse(String(init?.body))).toEqual({ urls: result.urls });
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      return new Response(JSON.stringify(result), { status: 200 });
    });
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      await expect(new LuxApiClient().updateAdminPluginStore(result.urls)).resolves.toEqual(result);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    } finally {
      cookie.restore();
    }
  });

  it("unwraps the authenticated user from the login envelope", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ user: { id: "admin-1", canManageServer: true }, csrfToken: "csrf" }), {
        status: 200,
      }),
    );

    await expect(new LuxApiClient().login("admin", "password")).resolves.toEqual({
      id: "admin-1",
      canManageServer: true,
    });
  });

  it("posts invitation credentials only in the JSON body without persisting them", async () => {
    const input = {
      token: "invitation-secret",
      username: "invited-user",
      displayName: "Invited User",
      password: "invited-user-password",
    };
    const storage = installLocalStorage(null);
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ created: true }), { status: 201 }),
    );
    try {
      await expect(new LuxApiClient().acceptUserInvitation(input)).resolves.toEqual({ created: true });
      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/auth/invitations/accept");
      expect(options?.method).toBe("POST");
      expect(JSON.parse(String(options?.body))).toEqual(input);
      expect((options?.headers as Headers).get("Content-Type")).toBe("application/json");
      expect(storage.writes().join("\n")).not.toContain(input.token);
      expect(storage.writes().join("\n")).not.toContain(input.password);
    } finally {
      storage.restore();
    }
  });

  it.each([
    [400, "INVALID_REQUEST"],
    [409, "INVALID_REQUEST"],
    [413, "INVALID_REQUEST"],
    [503, "DATABASE_UNAVAILABLE"],
    [500, "INTERNAL"],
  ])("maps invitation acceptance HTTP %i to a structured error", async (status, code) => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({
      error: { code, message: "邀请暂时无法处理", requestId: "invitation-request" },
    }), { status }));
    await expect(new LuxApiClient().acceptUserInvitation({
      token: "invitation-secret",
      username: "invited-user",
      password: "invited-user-password",
    })).rejects.toMatchObject({ name: "ApiError", code, status, requestId: "invitation-request" });
  });

  it("preserves the invitation deployment path in its API request", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ created: true }), { status: 201 }),
    );
    await new LuxApiClient().acceptUserInvitation({ token: "token", username: "user", password: "password" }, "/proxy/lux/");
    expect(fetchMock.mock.calls[0]?.[0]).toBe("/proxy/lux/api/v1/auth/invitations/accept");
  });

  it.each(["//other.example.test", "https://other.example.test"])("rejects an external invitation deployment path %s", async (sitePath) => {
    const fetchMock = vi.spyOn(globalThis, "fetch");
    await expect(new LuxApiClient().acceptUserInvitation({ token: "token", username: "user", password: "password" }, sitePath))
      .rejects.toMatchObject({ code: "INVALID_REQUEST", status: 400 });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("submits public registration as anonymous JSON without caching credentials", async () => {
    const input = {
      email: "applicant@example.test",
      username: "applicant",
      displayName: "Public Applicant",
      password: "applicant-password",
    };
    const storage = installLocalStorage(null);
    const cookie = installCookieDocument("");
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        accepted: true,
        message: "若申请符合条件，我们会发送邮件",
      }), { status: 202 }),
    );
    try {
      await expect(new LuxApiClient().submitPublicUserRegistration(input, "/proxy/lux/"))
        .resolves.toEqual({ accepted: true, message: "若申请符合条件，我们会发送邮件" });
      const [path, options] = fetchMock.mock.calls[0] ?? [];
      const headers = options?.headers as Headers;
      expect(path).toBe("/proxy/lux/api/v1/auth/registrations");
      expect(options?.method).toBe("POST");
      expect(options?.credentials).toBe("omit");
      expect(options?.body).toBe(JSON.stringify(input));
      expect(headers.get("Content-Type")).toBe("application/json");
      expect(headers.has("X-CSRF-Token")).toBe(false);
      expect(storage.writes().join("\n")).not.toContain(input.password);
      expect(storage.writes().join("\n")).not.toContain(input.email);
      expect(cookie.current()).toBe("");
    } finally {
      storage.restore();
      cookie.restore();
    }
  });

  it("reads the public registration mode anonymously with its deployment path", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ registrationMode: "PUBLIC_EMAIL" }), { status: 200 }),
    );
    const storage = installLocalStorage(null);
    const cookie = installCookieDocument("lux_csrf=csrf-secret");
    try {
      await expect(new LuxApiClient().publicRegistrationSettings("/proxy/lux/"))
        .resolves.toEqual({ registrationMode: "PUBLIC_EMAIL" });
      const [path, options] = fetchMock.mock.calls[0] ?? [];
      const headers = options?.headers as Headers;
      expect(path).toBe("/proxy/lux/api/v1/auth/registrations/settings");
      expect(options?.method).toBeUndefined();
      expect(options?.credentials).toBe("omit");
      expect(headers.has("X-CSRF-Token")).toBe(false);
      expect(headers.has("X-Lux-Device-Id")).toBe(false);
      expect(storage.writes()).toHaveLength(0);
      expect(cookie.current()).toBe("lux_csrf=csrf-secret");
    } finally {
      storage.restore();
      cookie.restore();
    }
  });

  it.each(["//other.example.test", "https://other.example.test"])(
    "rejects an external public registration settings path %s",
    async (sitePath) => {
      const fetchMock = vi.spyOn(globalThis, "fetch");
      await expect(new LuxApiClient().publicRegistrationSettings(sitePath))
        .rejects.toMatchObject({ code: "INVALID_REQUEST", status: 400 });
      expect(fetchMock).not.toHaveBeenCalled();
    },
  );

  it("verifies public registration with a body-only token and no session", async () => {
    const token = "email-verification-secret";
    const storage = installLocalStorage(null);
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ verified: true, status: "PENDING_APPROVAL" }), { status: 200 }),
    );
    try {
      await expect(new LuxApiClient().verifyPublicUserRegistrationEmail({ token }, "/proxy/lux"))
        .resolves.toEqual({ verified: true, status: "PENDING_APPROVAL" });
      const [path, options] = fetchMock.mock.calls[0] ?? [];
      const headers = options?.headers as Headers;
      expect(path).toBe("/proxy/lux/api/v1/auth/registrations/verify-email");
      expect(options?.method).toBe("POST");
      expect(options?.credentials).toBe("omit");
      expect(options?.body).toBe(JSON.stringify({ token }));
      expect(String(path)).not.toContain(token);
      expect(headers.has("X-CSRF-Token")).toBe(false);
      expect(storage.writes().join("\n")).not.toContain(token);
    } finally {
      storage.restore();
    }
  });

  it("resends a registration email with its idempotency key in an anonymous JSON request", async () => {
    const input = { email: "applicant@example.test" };
    const idempotencyKey = "registration-resend-attempt-1";
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        accepted: true,
        message: "若申请符合条件，我们会发送邮件",
      }), { status: 202 }),
    );

    await expect(new LuxApiClient().resendPublicUserRegistrationEmail(
      input,
      idempotencyKey,
      "/proxy/lux",
    )).resolves.toEqual({ accepted: true, message: "若申请符合条件，我们会发送邮件" });
    const [path, options] = fetchMock.mock.calls[0] ?? [];
    const headers = options?.headers as Headers;
    expect(path).toBe("/proxy/lux/api/v1/auth/registrations/resend");
    expect(options?.method).toBe("POST");
    expect(options?.credentials).toBe("omit");
    expect(options?.body).toBe(JSON.stringify(input));
    expect(headers.get("Idempotency-Key")).toBe(idempotencyKey);
    expect(String(path)).not.toContain(idempotencyKey);
  });

  it.each([
    [400, "INVALID_REQUEST"],
    [403, "PERMISSION_DENIED"],
    [413, "INVALID_REQUEST"],
    [429, "RATE_LIMITED"],
    [503, "DATABASE_UNAVAILABLE"],
  ])("maps public registration HTTP %i to a structured error", async (status, code) => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(JSON.stringify({
      error: { code, message: "注册请求无效或已失效", requestId: "registration-request" },
    }), { status }));
    await expect(new LuxApiClient().submitPublicUserRegistration({
      email: "applicant@example.test",
      username: "applicant",
      password: "applicant-password",
    })).rejects.toMatchObject({
      name: "ApiError",
      code,
      status,
      requestId: "registration-request",
    });
  });

  it("loads the anonymous login background contract", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      expect(String(input)).toBe("/api/v1/auth/login-background");
      return new Response(JSON.stringify({
        source: "RECENTLY_ADDED",
        images: ["/emby/Items/123/Images/Primary?tag=poster-tag"],
      }), { status: 200 });
    });

    await expect(new LuxApiClient().loginBackground()).resolves.toEqual({
      source: "RECENTLY_ADDED",
      images: ["/emby/Items/123/Images/Primary?tag=poster-tag"],
    });
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("keeps the login CSRF nonce in memory when privacy mode blocks browser storage", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (String(input) === "/api/v1/auth/login") {
        return new Response(JSON.stringify({ user: { id: "user-1" }, csrfToken: "csrf from login" }), { status: 200 });
      }
      expect((init?.headers as Headers).get("X-CSRF-Token")).toBe("csrf from login");
      return new Response(null, { status: 204 });
    });
    const restoreClientState = installBlockedClientState();
    try {
      const client = new LuxApiClient();
      await client.login("user", "password");
      await client.setFavorite("item-1", true);
      await client.setPlayed("item-1", true);
      await client.logout();

      expect(fetchMock).toHaveBeenCalledTimes(4);
    } finally {
      restoreClientState();
    }
  });

  it("prefers the shared CSRF token updated by another tab over its stale memory copy", async () => {
    const headers: string[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (String(input) === "/api/v1/auth/login") {
        return new Response(JSON.stringify({ user: { id: "user-1" }, csrfToken: "old-tab-token" }), { status: 200 });
      }
      headers.push((init?.headers as Headers).get("X-CSRF-Token") ?? "");
      return new Response(null, { status: 204 });
    });
    const cookieDocument = installCookieDocument("");
    const storage = installLocalStorage(null);
    try {
      const client = new LuxApiClient();
      await client.login("user", "password");
      Object.defineProperty(globalThis, "localStorage", {
        configurable: true,
        value: { getItem: () => "new-tab-token", setItem() {}, removeItem() {} },
      });
      await client.setFavorite("item-1", true);
      expect(headers).toEqual(["new-tab-token"]);
    } finally {
      storage.restore();
      cookieDocument.restore();
    }
  });

  it("prefers a fresh lux_csrf cookie over a stale in-memory token when storage is empty or blocked", async () => {
    const headers: string[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      if (String(input) === "/api/v1/auth/login") {
        return new Response(JSON.stringify({ user: { id: "user-1" }, csrfToken: "stale-memory-token" }), { status: 200 });
      }
      headers.push((init?.headers as Headers).get("X-CSRF-Token") ?? "");
      return new Response(null, { status: 204 });
    });
    const cookieDocument = installCookieDocument("");
    const storage = installLocalStorage(null);
    try {
      const client = new LuxApiClient();
      await client.login("user", "password");
      // Simulate localStorage cleared/unavailable while another tab refreshed the shared cookie.
      storage.restore();
      Object.defineProperty(globalThis, "localStorage", {
        configurable: true,
        value: {
          getItem() { throw new Error("storage blocked"); },
          setItem() { throw new Error("storage blocked"); },
          removeItem() { throw new Error("storage blocked"); },
        },
      });
      document.cookie = "lux_csrf=fresh-cookie-token";
      await client.setFavorite("item-1", true);
      expect(headers).toEqual(["fresh-cookie-token"]);
    } finally {
      storage.restore();
      cookieDocument.restore();
    }
  });

  it("uses the stored CSRF token when a proxy leaves only the session cookie", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const path = String(input);
      if (path === "/api/v1/playback/sessions") {
        return new Response(JSON.stringify({
          sessionId: "session-1",
          playSessionId: null,
          sourceId: "source-1",
          tier: 0,
          expiresAt: 1_900_000_000,
          plan: { type: "DIRECT", url: "/api/v1/items/item-1/stream" },
        }), { status: 200 });
      }
      return new Response(null, { status: 204 });
    });
    const cookieDocument = installCookieDocument("lux_session=session-only");
    const storage = installLocalStorage("csrf-from-login");
    try {
      const client = new LuxApiClient();
      await client.setFavorite("item-1", true);
      await client.setPlayed("item-1", true);
      await client.createWebPlaybackSession("item-1", "source-1", {
        directPlay: true,
        hls: false,
        videoCopyToFmp4: false,
        audioCopyToFmp4: false,
        hardwareTranscode: false,
        softwareTranscode: false,
      });
      await client.logout();

      expect(fetchMock.mock.calls).toHaveLength(4);
      for (const [, options] of fetchMock.mock.calls) {
        expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-from-login");
      }
      expect(storage.current()).toBe(null);
    } finally {
      storage.restore();
      cookieDocument.restore();
    }
  });

  it("restores the CSRF cookie from the login envelope when a proxy drops Set-Cookie", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ user: { id: "user-1" }, csrfToken: "csrf from json" }), { status: 200 }),
    );
    const cookieDocument = installCookieDocument("");
    const storage = installLocalStorage(null);
    try {
      await new LuxApiClient().login("user", "password");

      expect(cookieDocument.current()).toBe("lux_csrf=csrf%20from%20json; Path=/; SameSite=Lax");
      expect(storage.current()).toBe("csrf from json");
    } finally {
      storage.restore();
      cookieDocument.restore();
    }
  });

  it("clears client-side CSRF state after logout succeeds", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
    const cookieDocument = installCookieDocument("lux_csrf=csrf-token");
    const storage = installLocalStorage("csrf-token");
    try {
      await new LuxApiClient().logout();

      expect(cookieDocument.current()).toBe("lux_csrf=; Path=/; Max-Age=0; SameSite=Lax");
      expect(storage.current()).toBe(null);
    } finally {
      storage.restore();
      cookieDocument.restore();
    }
  });

  it("sends non-sensitive TMDb language and API address settings without requiring an API key", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ plugin: { id: "tmdb" } }), { status: 200 }),
    );
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await new LuxApiClient().updateAdminPluginConfig("tmdb", {
      preferredLanguage: "zh-CN",
      languageFallbackEnabled: false,
      fallbackLanguages: ["zh-SG", "zh-HK", "zh-TW"],
      alternateApiEnabled: true,
      apiBaseUrl: "https://api.tmdb.org",
    });

    expect(JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))).toEqual({
      preferredLanguage: "zh-CN",
      languageFallbackEnabled: false,
      fallbackLanguages: ["zh-SG", "zh-HK", "zh-TW"],
      alternateApiEnabled: true,
      apiBaseUrl: "https://api.tmdb.org",
    });
  });

  it("saves media-info configuration and starts the configured plugin", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path.endsWith("/config")) {
        expect(init?.method).toBe("PUT");
        expect(JSON.parse(String(init?.body))).toEqual({
          libraryIds: ["library-1"],
          concurrency: 3,
          existingInfoPolicy: "SKIP",
          writeSidecars: true,
          schedule: "0 3 * * *",
        });
        return new Response(JSON.stringify({ plugin: { id: "org.lux.strm-media-info" } }), { status: 200 });
      }
      expect(path).toBe("/api/v1/admin/plugins/org.lux.strm-media-info/run");
      expect(init?.method).toBe("POST");
      return new Response(JSON.stringify({ operationId: "operation-1", jobs: [] }), { status: 202 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.updateAdminPluginConfig("org.lux.strm-media-info", {
      libraryIds: ["library-1"],
      concurrency: 3,
      existingInfoPolicy: "SKIP",
      writeSidecars: true,
      schedule: "0 3 * * *",
    })).resolves.toEqual({ plugin: { id: "org.lux.strm-media-info" } });
    await expect(client.runAdminPlugin("org.lux.strm-media-info")).resolves.toEqual({
      operationId: "operation-1",
      jobs: [],
    });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("returns the authenticated user and server name when restoring a session", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ user: { id: "admin-1", canManageServer: true }, serverName: "客厅 Lux" }), { status: 200 }),
    );

    await expect(new LuxApiClient().me()).resolves.toEqual({
      user: {
        id: "admin-1",
        canManageServer: true,
      },
      serverName: "客厅 Lux",
    });
  });

  it("uses the Web playback session contract for plans, events, heartbeats, and stop", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const path = String(input);
      if (path === "/api/v1/playback/sessions") {
        expect(init?.method).toBe("POST");
        expect(JSON.parse(String(init?.body))).toEqual({
          itemId: "item-1",
          sourceId: "source-1",
          capabilities: {
            directPlay: false,
            hls: true,
            videoCopyToFmp4: true,
            audioCopyToFmp4: false,
            hardwareTranscode: false,
            softwareTranscode: true,
          },
        });
        return new Response(JSON.stringify({
          sessionId: "session-1",
          playSessionId: "lux-web:session-1",
          sourceId: "source-1",
          tier: 2,
          expiresAt: 1_900_000_000,
          plan: { type: "SERVER_HLS", tier: 2, manifestUrl: "/manifest.m3u8" },
        }), { status: 200 });
      }
      if (path.endsWith("/events")) {
        expect(init?.method).toBe("POST");
        expect(JSON.parse(String(init?.body))).toMatchObject({
          eventId: "event-1",
          sequence: 1,
          state: "PLAYING",
          positionTicks: 100,
        });
        return new Response(JSON.stringify({ accepted: true, duplicate: false, stale: false }), { status: 200 });
      }
      if (path.endsWith("/heartbeat")) {
        expect(init?.method).toBe("POST");
        return new Response(JSON.stringify({ sessionId: "session-1", expiresAt: 1_900_000_100 }), { status: 200 });
      }
      expect(path).toBe("/api/v1/playback/sessions/session-1");
      expect(init?.method).toBe("DELETE");
      return new Response(null, { status: 204 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    const client = new LuxApiClient();
    await expect(client.createWebPlaybackSession("item-1", "source-1", {
      directPlay: false,
      hls: true,
      videoCopyToFmp4: true,
      audioCopyToFmp4: false,
      hardwareTranscode: false,
      softwareTranscode: true,
    })).resolves.toMatchObject({ sessionId: "session-1", tier: 2 });
    await expect(client.webPlaybackEvent("session-1", {
      eventId: "event-1",
      sequence: 1,
      state: "PLAYING",
      positionTicks: 100,
      durationTicks: 1_000,
    })).resolves.toEqual({ accepted: true, duplicate: false, stale: false });
    await expect(client.webPlaybackHeartbeat("session-1")).resolves.toEqual({
      sessionId: "session-1",
      expiresAt: 1_900_000_100,
    });
    await expect(client.stopWebPlaybackSession("session-1")).resolves.toBeUndefined();
    expect(fetchMock).toHaveBeenCalledTimes(4);
  });

  it("uses the playback bootstrap contract for item, state, and session data", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      expect(String(input)).toBe("/api/v1/playback/bootstrap");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body))).toEqual({
        itemId: "item-1",
        sourceId: "source-1",
        capabilities: {
          directPlay: true,
          hls: true,
          videoCopyToFmp4: true,
          audioCopyToFmp4: true,
          hardwareTranscode: false,
          softwareTranscode: true,
        },
      });
      return new Response(JSON.stringify({
        item: { id: "item-1", mediaSources: [{ id: "source-1", isDefault: true }] },
        playback: { itemId: "item-1", positionTicks: 42, isPlayed: false },
        session: {
          sessionId: "session-1",
          playSessionId: "lux-web:session-1",
          sourceId: "source-1",
          tier: 0,
          expiresAt: 1_900_000_000,
          plan: { type: "DIRECT", url: "/api/v1/playback/sessions/session-1/direct" },
        },
      }), { status: 200 });
    });

    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });

    await expect(new LuxApiClient().createWebPlaybackBootstrap("item-1", "source-1", {
      directPlay: true,
      hls: true,
      videoCopyToFmp4: true,
      audioCopyToFmp4: true,
      hardwareTranscode: false,
      softwareTranscode: true,
    })).resolves.toMatchObject({
      item: { id: "item-1" },
      playback: { positionTicks: 42 },
      session: { sessionId: "session-1" },
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("forwards the maxHeight selection into session and bootstrap bodies", async () => {
    const bodies: Record<string, unknown>[] = [];
    vi.spyOn(globalThis, "fetch").mockImplementation(async (_input, init) => {
      bodies.push(JSON.parse(String(init?.body)) as Record<string, unknown>);
      return new Response(JSON.stringify({
        item: { id: "item-1", mediaSources: [{ id: "source-1", isDefault: true }] },
        playback: { itemId: "item-1", positionTicks: 0, isPlayed: false },
        session: {
          sessionId: "session-1",
          playSessionId: "lux-web:session-1",
          sourceId: "source-1",
          tier: 0,
          expiresAt: 1_900_000_000,
          plan: { type: "DIRECT", url: "/api/v1/playback/sessions/session-1/direct" },
        },
      }), { status: 200 });
    });
    Object.defineProperty(globalThis, "document", {
      configurable: true,
      value: { cookie: "lux_csrf=csrf-token" },
    });
    const capabilities = {
      directPlay: true,
      hls: true,
      videoCopyToFmp4: true,
      audioCopyToFmp4: true,
      hardwareTranscode: false,
      softwareTranscode: true,
    };

    const client = new LuxApiClient();
    await client.createWebPlaybackSession("item-1", "source-1", capabilities, undefined, {
      maxHeight: 720,
      audioStreamIndex: 2,
    });
    await client.createWebPlaybackBootstrap("item-1", "source-1", capabilities, undefined, {
      maxHeight: 1080,
    });

    expect(bodies[0]).toMatchObject({
      itemId: "item-1",
      sourceId: "source-1",
      maxHeight: 720,
      audioStreamIndex: 2,
    });
    expect(bodies[1]).toMatchObject({ itemId: "item-1", sourceId: "source-1", maxHeight: 1080 });
    // The legacy bitrate ceiling is no longer part of the player's request.
    expect(bodies[0]).not.toHaveProperty("maxBitrate");
    expect(bodies[1]).not.toHaveProperty("maxBitrate");
  });

  it("forwards cancellation to playback bootstrap requests", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        item: { id: "item-1", mediaSources: [{ id: "source-1", isDefault: true }] },
        playback: { itemId: "item-1", positionTicks: 0, isPlayed: false },
        session: { sessionId: null, sourceId: "source-1", tier: 0, expiresAt: 0, plan: { type: "UNSUPPORTED", reason: "test" } },
      }), { status: 200 }),
    );
    const signal = new AbortController().signal;

    await new LuxApiClient().createWebPlaybackBootstrap("item-1", undefined, {
      directPlay: true,
      hls: true,
      videoCopyToFmp4: false,
      audioCopyToFmp4: false,
      hardwareTranscode: false,
      softwareTranscode: true,
    }, signal);

    expect(fetchMock.mock.calls[0]?.[1]?.signal).toBe(signal);
  });

  it("reads Lux Web danmaku metadata without using the Emby compatibility route", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({
        available: true,
        format: "BILIBILI_XML",
        sourceId: "source / 4k",
        rawUrl: "/api/v1/items/item-1/danmaku/raw?sourceId=source%20%2F%204k",
      }), { status: 200 }),
    );

    await expect(new LuxApiClient().webDanmaku("item-1", "source / 4k")).resolves.toEqual({
      available: true,
      format: "BILIBILI_XML",
      sourceId: "source / 4k",
      rawUrl: "/api/v1/items/item-1/danmaku/raw?sourceId=source%20%2F%204k",
    });

    expect(fetchMock.mock.calls[0]?.[0]).toBe(
      "/api/v1/items/item-1/danmaku?sourceId=source%20%2F%204k",
    );
  });

  it("sends admin invitation list and lifecycle requests through the typed API client", async () => {
    const invitation = {
      id: "invitation-1",
      recipientEmail: "person@example.test",
      createdByUserId: "admin-1",
      acceptedUserId: null,
      status: "PENDING",
      presetId: "builtin-user",
      presetName: "普通用户",
      presetVersion: 1,
      expiresAt: 1_800_000_000,
      acceptedAt: null,
      revokedAt: null,
      createdAt: 1_790_000_000,
      updatedAt: 1_790_000_000,
    };
    const page = { invitations: [invitation], page: 2, pageSize: 50, totalCount: 61 };
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify(page), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({
        invitation,
        invitationUrl: "/register/invitation#token=one-time-token",
        emailQueued: true,
      }), { status: 201 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ emailQueued: true }), { status: 202 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ revoked: true }), { status: 200 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserInvitations({ page: 2, pageSize: 50, status: "pending" }))
        .resolves.toEqual(page);
      const [listPath, listOptions] = fetchMock.mock.calls[0] ?? [];
      const listUrl = new URL(String(listPath), "https://lux.example.test");
      expect(listUrl.pathname).toBe("/api/v1/admin/user-invitations");
      expect(listUrl.searchParams.get("page")).toBe("2");
      expect(listUrl.searchParams.get("pageSize")).toBe("50");
      expect(listUrl.searchParams.get("status")).toBe("pending");
      expect(listOptions?.method).toBeUndefined();

      const createInput = { recipientEmail: "person@example.test", presetId: "builtin-user" };
      await expect(client.createAdminUserInvitation(createInput)).resolves.toMatchObject({
        invitation,
        emailQueued: true,
      });
      const [createPath, createOptions] = fetchMock.mock.calls[1] ?? [];
      expect(createPath).toBe("/api/v1/admin/user-invitations");
      expect(createOptions?.method).toBe("POST");
      expect(JSON.parse(String(createOptions?.body))).toEqual(createInput);
      expect((createOptions?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");

      await expect(client.resendAdminUserInvitation("invitation/1", "retry-key-1"))
        .resolves.toEqual({ emailQueued: true });
      const [resendPath, resendOptions] = fetchMock.mock.calls[2] ?? [];
      expect(resendPath).toBe("/api/v1/admin/user-invitations/invitation%2F1/resend");
      expect(resendOptions?.method).toBe("POST");
      expect((resendOptions?.headers as Headers).get("Idempotency-Key")).toBe("retry-key-1");
      expect((resendOptions?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");

      await client.revokeAdminUserInvitation("invitation/1");
      const [revokePath, revokeOptions] = fetchMock.mock.calls[3] ?? [];
      expect(revokePath).toBe("/api/v1/admin/user-invitations/invitation%2F1/revoke");
      expect(revokeOptions?.method).toBe("POST");
      expect((revokeOptions?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      expect(fetchMock).toHaveBeenCalledTimes(4);
    } finally {
      cookie.restore();
    }
  });

  it("sends admin registration review list, approval, and rejection through the typed API client", async () => {
    const permissions = {
      libraryAccessMode: "SELECTED",
      libraryIds: ["library-1"],
      canDownload: false,
      canPlay: true,
      maxSimultaneousPlaybacks: 2,
      allowRemux: true,
      allowAudioTranscode: true,
      allowVideoTranscode: false,
    };
    const page = {
      requests: [{
        id: "registration/1",
        recipientEmail: "person@example.test",
        status: "PENDING_APPROVAL",
        createdAt: 1_790_000_000,
        emailVerifiedAt: 1_790_000_100,
        permissions,
      }],
      page: 1,
      pageSize: 20,
      totalCount: 1,
    };
    const fetchMock = vi.spyOn(globalThis, "fetch")
      .mockResolvedValueOnce(new Response(JSON.stringify(page), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ approved: true, userId: "user-1" }), { status: 200 }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ rejected: true }), { status: 200 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.adminUserRegistrations({ page: 1, pageSize: 20 })).resolves.toEqual(page);
      const [listPath, listOptions] = fetchMock.mock.calls[0] ?? [];
      const listUrl = new URL(String(listPath), "https://lux.example.test");
      expect(listUrl.pathname).toBe("/api/v1/admin/user-registrations");
      expect(listUrl.searchParams.get("page")).toBe("1");
      expect(listUrl.searchParams.get("pageSize")).toBe("20");
      expect(listOptions?.method).toBeUndefined();

      await expect(client.approveAdminUserRegistration("registration/1", { permissions }))
        .resolves.toEqual({ approved: true, userId: "user-1" });
      const [approvePath, approveOptions] = fetchMock.mock.calls[1] ?? [];
      expect(approvePath).toBe("/api/v1/admin/user-registrations/registration%2F1/approve");
      expect(approveOptions?.method).toBe("POST");
      expect(JSON.parse(String(approveOptions?.body))).toEqual({ permissions });
      expect((approveOptions?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");

      await expect(client.rejectAdminUserRegistration("registration/1")).resolves.toEqual({ rejected: true });
      const [rejectPath, rejectOptions] = fetchMock.mock.calls[2] ?? [];
      expect(rejectPath).toBe("/api/v1/admin/user-registrations/registration%2F1/reject");
      expect(rejectOptions?.method).toBe("POST");
      expect((rejectOptions?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
      expect(fetchMock).toHaveBeenCalledTimes(3);
    } finally {
      cookie.restore();
    }
  });

  it("removes an item from continue watching with DELETE and CSRF token", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 204 }));
    const cookie = installCookieDocument("lux_csrf=csrf-token");

    try {
      const client = new LuxApiClient();
      await expect(client.removeContinueWatching("item/1")).resolves.toBeUndefined();
      const [path, options] = fetchMock.mock.calls[0] ?? [];
      expect(path).toBe("/api/v1/continue-watching/item%2F1");
      expect(options?.method).toBe("DELETE");
      expect((options?.headers as Headers).get("X-CSRF-Token")).toBe("csrf-token");
    } finally {
      cookie.restore();
    }
  });
});
