import { useMutation } from "@tanstack/react-query";
import { UserRound } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { LuxButton } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import {
  calculateAvatarCrop,
  cropAvatarImage,
  DEFAULT_AVATAR_CROP,
  validateAvatarFile,
  type AvatarCrop,
} from "../avatar-image";

export function AvatarEditorSection({
  displayName,
  displayedAvatarUrl,
  pendingAvatarUrl,
  onPendingAvatarUrlChange,
  onAvatarImageFailed,
  onAvatarUploaded,
}: {
  displayName: string;
  displayedAvatarUrl: string | null;
  pendingAvatarUrl: string | null;
  onPendingAvatarUrlChange: (url: string | null) => void;
  onAvatarImageFailed: () => void;
  onAvatarUploaded: (nextUrl: string) => void;
}) {
  const [pendingAvatarFile, setPendingAvatarFile] = useState<File | null>(null);
  const [pendingAvatarDimensions, setPendingAvatarDimensions] = useState<{ width: number; height: number } | null>(null);
  const [avatarCrop, setAvatarCrop] = useState<AvatarCrop>(DEFAULT_AVATAR_CROP);
  const [avatarReading, setAvatarReading] = useState(false);
  const [avatarPreparing, setAvatarPreparing] = useState(false);
  const [avatarNotice, setAvatarNotice] = useState<string | null>(null);
  const [avatarNoticeIsError, setAvatarNoticeIsError] = useState(false);
  const readSeqRef = useRef(0);
  const activeReaderRef = useRef<FileReader | null>(null);

  useEffect(() => () => {
    readSeqRef.current += 1;
    activeReaderRef.current?.abort();
    activeReaderRef.current = null;
  }, []);

  const avatarUpload = useMutation({
    mutationFn: (file: File) => api.uploadAvatar(file),
    onSuccess: () => {
      onAvatarUploaded(api.avatarUrl(String(Date.now())));
      setPendingAvatarFile(null);
      setPendingAvatarDimensions(null);
      setAvatarNotice("头像已保存");
      setAvatarNoticeIsError(false);
    },
    onError: (error) => {
      setAvatarNotice(error instanceof Error ? `头像保存失败：${error.message}` : "头像保存失败，请重试。");
      setAvatarNoticeIsError(true);
    },
  });

  const resetPendingAvatar = (errorMessage: string) => {
    setPendingAvatarFile(null);
    setPendingAvatarDimensions(null);
    onPendingAvatarUrlChange(null);
    setAvatarReading(false);
    setAvatarNotice(errorMessage);
    setAvatarNoticeIsError(true);
  };

  const selectAvatar = (file: File | undefined) => {
    if (!file) return;
    readSeqRef.current += 1;
    const readSeq = readSeqRef.current;
    activeReaderRef.current?.abort();
    activeReaderRef.current = null;

    const validationError = validateAvatarFile(file);
    if (validationError) {
      resetPendingAvatar(validationError);
      return;
    }

    setAvatarNotice(null);
    setAvatarNoticeIsError(false);
    setPendingAvatarFile(file);
    setPendingAvatarDimensions(null);
    onPendingAvatarUrlChange(null);
    setAvatarCrop(DEFAULT_AVATAR_CROP);
    setAvatarReading(true);
    const reader = new FileReader();
    activeReaderRef.current = reader;
    reader.onload = () => {
      if (readSeq !== readSeqRef.current) return;
      if (activeReaderRef.current === reader) activeReaderRef.current = null;
      const result = typeof reader.result === "string" ? reader.result : null;
      if (!result) {
        resetPendingAvatar("头像读取失败，请重试。");
        return;
      }
      onPendingAvatarUrlChange(result);
      setAvatarReading(false);
    };
    reader.onerror = () => {
      if (readSeq !== readSeqRef.current) return;
      if (activeReaderRef.current === reader) activeReaderRef.current = null;
      resetPendingAvatar("头像读取失败，请重试。");
    };
    reader.onabort = () => {
      if (readSeq !== readSeqRef.current) return;
      if (activeReaderRef.current === reader) activeReaderRef.current = null;
      setAvatarReading(false);
    };
    reader.readAsDataURL(file);
  };

  const saveAvatar = async () => {
    if (!pendingAvatarFile || !pendingAvatarUrl || avatarReading || avatarPreparing || avatarUpload.isPending) return;
    setAvatarPreparing(true);
    try {
      avatarUpload.mutate(await cropAvatarImage(pendingAvatarFile, avatarCrop));
    } catch (error) {
      setAvatarNotice(error instanceof Error ? `头像处理失败：${error.message}` : "头像图片处理失败，请重试。");
      setAvatarNoticeIsError(true);
    } finally {
      setAvatarPreparing(false);
    }
  };

  const cropPreviewSize = 144;
  const cropPreviewStyle = pendingAvatarDimensions
    && pendingAvatarDimensions.width > 0
    && pendingAvatarDimensions.height > 0
    ? (() => {
      const crop = calculateAvatarCrop(pendingAvatarDimensions.width, pendingAvatarDimensions.height, avatarCrop);
      const scale = cropPreviewSize / crop.size;
      return {
        width: `${pendingAvatarDimensions.width * scale}px`,
        height: `${pendingAvatarDimensions.height * scale}px`,
        left: `${-crop.x * scale}px`,
        top: `${-crop.y * scale}px`,
      };
    })()
    : undefined;

  return (
    <div className="lux-account-profile-editor">
      <div className="lux-account-profile-editor-main">
        <div className="lux-settings-avatar lux-settings-avatar-large">
          {displayedAvatarUrl ? (
            <img
              src={displayedAvatarUrl}
              alt={`${displayName} 的头像`}
              onError={pendingAvatarUrl ? undefined : onAvatarImageFailed}
            />
          ) : <UserRound size={27} />}
        </div>
        <div className="lux-account-profile-editor-copy">
          <strong>头像</strong>
          <p>支持 JPG、PNG 或 WebP 图片，可自由缩放并调整圆形取景位置。</p>
        </div>
        <div className="lux-account-avatar-actions">
          <label className="lux-upload-button">
            <span>{displayedAvatarUrl ? "更换头像" : "选择头像"}</span>
            <input
              type="file"
              accept="image/jpeg,image/png,image/webp"
              disabled={avatarPreparing || avatarUpload.isPending}
              onChange={(event) => {
                selectAvatar(event.target.files?.[0]);
                event.currentTarget.value = "";
              }}
            />
          </label>
          <LuxButton
            tone={pendingAvatarFile && pendingAvatarUrl ? "primary" : "secondary"}
            size="compact"
            type="button"
            onClick={saveAvatar}
            disabled={!pendingAvatarFile || !pendingAvatarUrl || avatarReading || avatarPreparing || avatarUpload.isPending}
          >
            {avatarUpload.isPending ? "保存中…" : avatarPreparing ? "裁切中…" : avatarReading ? "读取中…" : "保存头像"}
          </LuxButton>
        </div>
      </div>
      {pendingAvatarUrl ? (
        <div className="lux-account-avatar-cropper">
          <div className="lux-avatar-crop-preview" role="img" aria-label="头像裁切预览">
            <img
              src={pendingAvatarUrl}
              alt=""
              onLoad={(event) => {
                const { naturalWidth, naturalHeight } = event.currentTarget;
                if (
                  !Number.isFinite(naturalWidth)
                  || !Number.isFinite(naturalHeight)
                  || naturalWidth <= 0
                  || naturalHeight <= 0
                ) {
                  resetPendingAvatar("头像图片尺寸无效，请选择有效的 JPEG、PNG 或 WebP 文件。");
                  return;
                }
                setPendingAvatarDimensions({
                  width: naturalWidth,
                  height: naturalHeight,
                });
              }}
              onError={() => {
                resetPendingAvatar("头像图片无法预览，请选择有效的 JPEG、PNG 或 WebP 文件。");
              }}
              style={cropPreviewStyle}
            />
          </div>
          <div className="lux-avatar-crop-controls">
            <label>
              <span>缩放 <output>{avatarCrop.zoom.toFixed(2)}×</output></span>
              <input
                type="range"
                aria-label="头像缩放"
                min="1"
                max="3"
                step="0.05"
                value={avatarCrop.zoom}
                onChange={(event) => setAvatarCrop((current) => ({ ...current, zoom: Number(event.target.value) }))}
              />
            </label>
            <label>
              <span>水平位置</span>
              <input
                type="range"
                aria-label="头像水平位置"
                min="-1"
                max="1"
                step="0.01"
                value={avatarCrop.horizontal}
                onChange={(event) => setAvatarCrop((current) => ({ ...current, horizontal: Number(event.target.value) }))}
              />
            </label>
            <label>
              <span>垂直位置</span>
              <input
                type="range"
                aria-label="头像垂直位置"
                min="-1"
                max="1"
                step="0.01"
                value={avatarCrop.vertical}
                onChange={(event) => setAvatarCrop((current) => ({ ...current, vertical: Number(event.target.value) }))}
              />
            </label>
            <button
              className="lux-avatar-crop-reset"
              type="button"
              aria-label="重置头像裁切"
              onClick={() => setAvatarCrop(DEFAULT_AVATAR_CROP)}
            >
              重置
            </button>
            <small>保存后会生成透明边缘的圆形头像。</small>
          </div>
        </div>
      ) : null}
      {avatarNotice ? (
        <p className="lux-account-notice" role={avatarNoticeIsError ? "alert" : "status"}>{avatarNotice}</p>
      ) : null}
    </div>
  );
}
