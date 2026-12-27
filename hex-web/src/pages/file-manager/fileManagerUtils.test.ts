import test from "node:test"
import assert from "node:assert/strict"
import { resolveCloudStorageId, type CloudStorageRoot } from "./fileManagerUtils.ts"

const sampleStorages: CloudStorageRoot[] = [
  {
    id: "115-admin-1001",
    name: "主账号",
    type: "115",
    role: "admin",
    uid: "1001",
    aliases: ["主号A", "main-web"],
  },
  {
    id: "115-guest-2002",
    name: "访客小号1",
    type: "115",
    role: "guest",
    uid: "2002",
    aliases: ["小号1-iOS"],
  },
  {
    id: "storage:nas-webdav",
    name: "nas-webdav",
    driver_name: "nas-webdav",
    type: "webdav",
  },
  {
    id: "storage:alist-main",
    name: "alist-main",
    driver_name: "alist-main",
    type: "openlist",
  },
]

test("resolveCloudStorageId matches 115 admin and guest by uid, role, and aliases", () => {
  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      storageType: "115",
      role: "admin",
      uid: "1001",
      name: "主账号",
    }),
    "115-admin-1001",
  )

  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      storageType: "115",
      role: "guest",
      uid: "2002",
    }),
    "115-guest-2002",
  )

  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      storageType: "115",
      role: "guest",
      name: "小号1-iOS",
    }),
    "115-guest-2002",
  )

  // Admin fallback when uid/name are not yet fetched
  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      storageType: "115",
      role: "admin",
    }),
    "115-admin-1001",
  )
})

test("resolveCloudStorageId matches external storage plugin instances", () => {
  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      driverName: "storage:nas-webdav",
      storageType: "webdav",
      name: "nas-webdav",
    }),
    "storage:nas-webdav",
  )

  assert.equal(
    resolveCloudStorageId(sampleStorages, {
      source: "cloud",
      storageType: "openlist",
      name: "alist-main",
    }),
    "storage:alist-main",
  )
})
