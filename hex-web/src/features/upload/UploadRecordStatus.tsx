import { Upload, Zap } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import type { UploadRecord } from "./types"

export default function UploadRecordStatus({ record }: { record: UploadRecord }) {
  if (record.status === "uploaded") {
    if (record.upload_type === "rapid") {
      return (
        <Badge variant="teal">
          <Zap className="h-3.5 w-3.5" />
          秒传成功
        </Badge>
      )
    }
    return (
      <Badge variant="success">
        <Upload className="h-3.5 w-3.5" />
        上传成功
      </Badge>
    )
  }
  if (record.status === "skipped") {
    return <Badge variant="warning">已跳过</Badge>
  }
  if (record.status === "failed") {
    return <Badge variant="destructive">失败</Badge>
  }
  if (record.status === "uploading") {
    return <Badge variant="blue">上传中</Badge>
  }
  if (record.status === "pending") {
    return <Badge>等待中</Badge>
  }
  if (record.status === "canceled") {
    return <Badge>已停止</Badge>
  }
  return <Badge>{record.status}</Badge>
}
