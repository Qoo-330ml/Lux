import { useState } from "react"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import type {
  ClipboardState,
  CloudStorageRoot,
  FileOperationStatus,
  FileSource,
  ManagedFile,
  OrganizerTask,
  StorageKind,
} from "./fileManagerUtils"

type UseFileManagerActionsParams = {
  source: FileSource
  root: string
  driverName: string
  path: string
  selectedFiles: ManagedFile[]
  activeCloudStorage?: CloudStorageRoot
  organizerTasks: OrganizerTask[]
  clearSelection: () => void
  loadFiles: (refresh?: boolean) => Promise<void>
  loadRapidStatus: () => Promise<void>
}

export function useFileManagerActions({
  source,
  root,
  driverName,
  path,
  selectedFiles,
  activeCloudStorage,
  organizerTasks,
  clearSelection,
  loadFiles,
  loadRapidStatus,
}: UseFileManagerActionsParams) {
  const { toast } = useToast()
  const [clipboard, setClipboard] = useState<ClipboardState | null>(null)
  const [pasting, setPasting] = useState(false)
  const [operations, setOperations] = useState<FileOperationStatus[]>([])
  const [organizing, setOrganizing] = useState(false)

  const requestBody = (extra: Record<string, unknown> = {}) => ({
    root,
    driver_name: driverName,
    path,
    paths: selectedFiles.map(file => file.path),
    ids: selectedFiles.map(file => file.id).filter(Boolean),
    ...extra,
  })

  const startOperation = (title: string, detail: string) => {
    const id = Date.now() + Math.floor(Math.random() * 1000)
    const operation: FileOperationStatus = { id, title, detail, state: "running", startedAt: Date.now() }
    setOperations(current => [operation, ...current].slice(0, 20))
    return id
  }

  const finishOperation = (id: number, state: "success" | "error", detail: string) => {
    setOperations(current => current.map(item => (item.id === id ? { ...item, state, detail } : item)))
  }

  const runOperation = async (endpoint: string, method: string, body: Record<string, unknown>, fallback: string) => {
    const operationID = startOperation(fallback.replace("失败", ""), `${selectedFiles.length || 1} 项执行中`)
    try {
      const res = await apiFetch(endpoint, { method, body: JSON.stringify(body) })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      finishOperation(operationID, "success", data.message || "操作完成")
      await loadFiles(source === "cloud")
    } catch (err: unknown) {
      const message = getErrorMessage(err, fallback)
      finishOperation(operationID, "error", message)
      toast({ variant: "error", text: message })
    }
  }

  const makeDir = () => {
    const name = prompt("请输入新目录名称")
    if (!name) return
    void runOperation(`/api/files/${source}/mkdir`, "POST", requestBody({ name }), "新建目录失败")
  }

  const rename = () => {
    if (selectedFiles.length !== 1) return
    const name = prompt("请输入新名称", selectedFiles[0].name)
    if (!name || name === selectedFiles[0].name) return
    void runOperation(`/api/files/${source}/rename`, "POST", requestBody({ path: selectedFiles[0].path, name }), "重命名失败")
  }

  const transfer = (operation: "move" | "copy") => {
    if (selectedFiles.length === 0) return
    if (source === "cloud" && operation === "copy") {
      if (!activeCloudStorage) {
        toast({ variant: "error", text: "未识别当前云端存储类型，无法复制" })
        return
      }
      const storageType: StorageKind = activeCloudStorage.type
      const copyable = selectedFiles.map(file => ({
        id: file.id || (storageType !== "115" ? `/${file.path.replace(/^\/+/, "")}` : ""),
        name: file.name,
        path: file.path,
        is_dir: file.is_dir,
      }))
      if (copyable.some(file => !file.id)) {
        toast({ variant: "error", text: "部分项目缺少文件 ID，无法复制" })
        return
      }
      setClipboard({
        source: "cloud",
        driverName,
        storageType,
        accountName: activeCloudStorage?.name || driverName,
        sourcePath: path,
        files: copyable,
      })
      clearSelection()
      return
    }
    if (source === "local" && operation === "copy") {
      setClipboard({
        source: "local",
        root,
        rootName: root,
        sourcePath: path,
        files: selectedFiles.map(file => ({ name: file.name, path: file.path, is_dir: file.is_dir })),
      })
      clearSelection()
      return
    }
    const destination = prompt(`请输入目标目录路径，根目录留空`, path)
    if (destination === null) return
    void runOperation(`/api/files/${source}/${operation}`, "POST", requestBody({ destination }), operation === "move" ? "移动失败" : "复制失败")
  }

  const rapidPaste = async () => {
    if (!clipboard || clipboard.source !== "cloud" || clipboard.driverName === driverName) return
    const operationID = startOperation("跨账号复制", `${clipboard.files.length} 项执行中`)
    setPasting(true)
    try {
      const res = await apiFetch("/api/files/115/rapid-transfer", {
        method: "POST",
        body: JSON.stringify({
          source_driver_name: clipboard.driverName,
          target_driver_name: driverName,
          source_ids: clipboard.files.map(file => file.id),
          source_path: clipboard.sourcePath,
          source_items: clipboard.files,
          destination: path,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || data.failures?.join("\n"))
      finishOperation(operationID, "success", data.message || "跨账号复制完成")
      toast({ variant: "success", text: data.message || "跨账号复制完成" })
      await loadRapidStatus()
      if (!data.message?.includes("任务已启动")) await loadFiles(true)
    } catch (err: unknown) {
      const message = getErrorMessage(err, "跨账号复制失败")
      finishOperation(operationID, "error", message)
      toast({ variant: "error", text: message })
    } finally {
      setPasting(false)
    }
  }

  const bridgePaste = async () => {
    if (!clipboard) return
    const target = source
    if (clipboard.source === target && !(clipboard.source === "cloud" && clipboard.driverName !== driverName)) return
    const title =
      clipboard.source === "cloud" && target === "local"
        ? "下载到本地"
        : clipboard.source === "local" && target === "cloud"
          ? `上传到 ${activeCloudStorage?.name || "云端"}`
          : "跨云端复制"
    const operationID = startOperation(title, `${clipboard.files.length} 项执行中`)
    setPasting(true)
    try {
      const body =
        clipboard.source === "cloud" && target === "local"
          ? {
              source: "cloud",
              target: "local",
              source_driver_name: clipboard.driverName,
              target_root: root,
              source_path: clipboard.sourcePath,
              source_ids: clipboard.files.map(file => file.id),
              source_items: clipboard.files,
              destination: path,
            }
          : clipboard.source === "local" && target === "cloud"
            ? {
                source: "local",
                target: "cloud",
                source_root: clipboard.root,
                target_driver_name: driverName,
                paths: clipboard.files.map(file => file.path),
                destination: path,
              }
            : {
                source: "cloud",
                target: "cloud",
                source_driver_name: clipboard.source === "cloud" ? clipboard.driverName : "",
                target_driver_name: driverName,
                source_path: clipboard.sourcePath,
                source_ids: clipboard.source === "cloud" ? clipboard.files.map(file => file.id) : [],
                source_items: clipboard.source === "cloud" ? clipboard.files : [],
                destination: path,
              }
      const res = await apiFetch("/api/files/bridge-copy", { method: "POST", body: JSON.stringify(body) })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || data.failures?.join("\n"))
      const detail =
        clipboard.source === "cloud" && target === "local"
          ? `已下载 ${data.downloaded || 0} 个，失败 ${data.failed || 0} 个`
          : `已上传 ${data.uploaded || 0} 个，秒传 ${data.rapid || 0} 个，普通上传 ${data.normal || 0} 个，已存在 ${data.existed || 0} 个，失败 ${data.failed || 0} 个`
      finishOperation(operationID, data.failed ? "error" : "success", detail)
      await loadFiles(source === "cloud")
    } catch (err: unknown) {
      const message = getErrorMessage(err, `${title}失败`)
      finishOperation(operationID, "error", message)
      toast({ variant: "error", text: message })
    } finally {
      setPasting(false)
    }
  }

  const pasteClipboard = async () => {
    if (!clipboard) return
    if (clipboard.source !== source) {
      await bridgePaste()
      return
    }
    if (source === "cloud") {
      if (clipboard.source !== "cloud") return
      if (clipboard.driverName !== driverName) {
        const targetType = activeCloudStorage?.type
        if (!targetType) {
          toast({ variant: "error", text: "未识别目标云端存储类型，无法粘贴" })
          return
        }
        if (clipboard.storageType === "115" && targetType === "115") {
          await rapidPaste()
        } else {
          await bridgePaste()
        }
        return
      }
      const operationID = startOperation("粘贴文件", `${clipboard.files.length} 项执行中`)
      setPasting(true)
      try {
        const res = await apiFetch("/api/files/cloud/copy", {
          method: "POST",
          body: JSON.stringify({
            driver_name: driverName,
            ids: clipboard.files.map(file => file.id),
            destination: path,
          }),
        })
        const data = await res.json()
        if (!res.ok) throw new Error(data.error)
        finishOperation(operationID, "success", data.message || "粘贴完成")
        await loadFiles(true)
      } catch (err: unknown) {
        const message = getErrorMessage(err, "粘贴失败")
        finishOperation(operationID, "error", message)
        toast({ variant: "error", text: message })
      } finally {
        setPasting(false)
      }
      return
    }
    if (clipboard.source !== "local") return
    if (clipboard.root !== root) {
      toast({ variant: "error", text: "暂不支持跨本地根目录粘贴，请切回复制来源所在的本地目录后再粘贴。" })
      return
    }
    const operationID = startOperation("粘贴文件", `${clipboard.files.length} 项执行中`)
    setPasting(true)
    try {
      const res = await apiFetch("/api/files/local/copy", {
        method: "POST",
        body: JSON.stringify({
          root,
          paths: clipboard.files.map(file => file.path),
          destination: path,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      finishOperation(operationID, "success", data.message || "粘贴完成")
      await loadFiles(false)
    } catch (err: unknown) {
      const message = getErrorMessage(err, "粘贴失败")
      finishOperation(operationID, "error", message)
      toast({ variant: "error", text: message })
    } finally {
      setPasting(false)
    }
  }

  const remove = () => {
    if (selectedFiles.length === 0 || !confirm(`确定删除选中的 ${selectedFiles.length} 个项目吗？此操作不可撤销。`)) return
    void runOperation(`/api/files/${source}`, "DELETE", requestBody(), "删除失败")
  }

  const runManualOrganize = async (selectedOrganizerTask: string, onSuccess: () => void) => {
    if (!selectedOrganizerTask) return
    const taskIndex = Number(selectedOrganizerTask)
    const task = organizerTasks[taskIndex]
    const operationID = startOperation("识别整理", `${selectedFiles.length} 项执行中`)
    setOrganizing(true)
    try {
      const body =
        source === "local"
          ? {
              source,
              task_index: taskIndex,
              root,
              paths: selectedFiles.map(file => file.path),
            }
          : {
              source,
              task_index: taskIndex,
              driver_name: driverName,
              source_driver_name: driverName,
              source_path: path,
              source_ids: selectedFiles.map(file => file.id).filter(Boolean),
              source_items: selectedFiles
                .map(file => ({ id: file.id, name: file.name, path: file.path, is_dir: file.is_dir, size: file.size }))
                .filter(file => file.id),
            }
      const res = await apiFetch("/api/files/organize", { method: "POST", body: JSON.stringify(body) })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      finishOperation(operationID, "success", `${task?.name || `整理任务 #${taskIndex + 1}`} 完成`)
      onSuccess()
      clearSelection()
      await loadFiles(source === "cloud")
    } catch (err: unknown) {
      const message = getErrorMessage(err, "识别整理失败")
      finishOperation(operationID, "error", message)
      toast({ variant: "error", text: message })
    } finally {
      setOrganizing(false)
    }
  }

  const cancelRapidTransfer = async () => {
    const res = await apiFetch("/api/files/115/rapid-transfer/cancel", { method: "POST" })
    const data = await res.json()
    if (!res.ok) {
      toast({ variant: "error", text: data.error || "取消失败" })
      return
    }
    await loadRapidStatus()
  }

  return {
    clipboard,
    setClipboard,
    pasting,
    operations,
    organizing,
    makeDir,
    rename,
    transfer,
    pasteClipboard,
    remove,
    runManualOrganize,
    cancelRapidTransfer,
  }
}
