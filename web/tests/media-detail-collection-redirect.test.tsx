// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { api } from "../src/lib/api/client";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let container: HTMLDivElement;
let root: Root;
let client: QueryClient;

function CollectionRouteProbe() {
  const location = useLocation();
  return <p data-testid="collection-route">{location.pathname}</p>;
}

beforeEach(() => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 60_000 } } });
  vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
  vi.spyOn(api, "playback").mockResolvedValue({ mediaSources: [] });
});

afterEach(() => {
  act(() => root.unmount());
  client.clear();
  container.remove();
  vi.restoreAllMocks();
});

async function renderDetail(itemId: string) {
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[`/items/${itemId}`]}>
          <Routes>
            <Route path="/items/:itemId" element={<MediaDetailPage />} />
            <Route path="/collections/:collectionId" element={<CollectionRouteProbe />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    );
  });
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)); });
}

it("redirects a global collection opened on the item detail route to the collection page", async () => {
  vi.spyOn(api, "item").mockResolvedValue({
    id: "box-1",
    title: "示例合集",
    itemType: "BOX_SET",
    libraryId: GLOBAL_COLLECTION_LIBRARY_ID,
  });

  await renderDetail("box-1");

  expect(container.querySelector("[data-testid='collection-route']")?.textContent).toBe("/collections/box-1");
});

it("keeps movies on the item detail route", async () => {
  vi.spyOn(api, "item").mockResolvedValue({ id: "movie-1", title: "电影", itemType: "MOVIE", libraryId: "library-1" });

  await renderDetail("movie-1");

  expect(container.querySelector("[data-testid='collection-route']")).toBeNull();
  expect(container.querySelector(".lux-detail-page")).not.toBeNull();
});
