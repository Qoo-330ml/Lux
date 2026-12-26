import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Save } from "lucide-react";
import { Fragment, useState } from "react";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminPlugin, AdminPluginConfigField } from "../../../lib/api/types";
import { LuxButton, LuxSelect, LuxSwitch, LuxTextarea, LuxTextField } from "../../../components/ui";
import {
  availabilityLabel,
  buildPluginConfigPayload,
  configFieldDomId,
  configFieldPairs,
  configStringValue,
  initialConfigValues,
  isSensitiveConfigField,
  isUploadedPluginImage,
  LOGIN_BACKGROUND_IMAGE_TYPES,
  looksLikeUrlField,
  MAX_PLUGIN_IMAGE_UPLOAD_BYTES,
  pluginConfigRequiredMissing,
  type PluginConfigValues,
} from "./configHelpers";

export function PluginConfigForm({ plugin, onClose }: { plugin: AdminPlugin; onClose: () => void }) {
  const queryClient = useQueryClient();
  const pairs = configFieldPairs(plugin.configFields);
  const detailFieldKeys = new Set(Array.from(pairs.values(), (pair) => pair.detail.key));
  const [values, setValues] = useState<PluginConfigValues>(() => initialConfigValues(plugin, pairs));
  const [dirtyFields, setDirtyFields] = useState<Set<string>>(() => new Set());
  const [uploadedImageFields, setUploadedImageFields] = useState<Record<string, boolean>>({});
  const [imageUploadErrors, setImageUploadErrors] = useState<Record<string, string>>({});
  const requiredMissing = pluginConfigRequiredMissing(plugin, plugin.configFields, pairs, values);
  const updateValue = (key: string, value: unknown) => {
    setValues((current) => ({ ...current, [key]: value }));
  };
  const updateSecret = (key: string, value: unknown) => {
    updateValue(key, value);
    setDirtyFields((current) => {
      const next = new Set(current);
      if (String(value ?? "").trim() === "") next.delete(key);
      else next.add(key);
      return next;
    });
  };
  const updateField = (field: AdminPluginConfigField, value: unknown) => {
    if (isSensitiveConfigField(field)) updateSecret(field.key, value);
    else updateValue(field.key, value);
  };
  const save = useMutation({
    mutationFn: () => api.updateAdminPluginConfig(plugin.id, buildPluginConfigPayload(plugin.configFields, pairs, values, dirtyFields)),
    onSuccess: () => {
      setDirtyFields(new Set());
      onClose();
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminPlugins });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminInstalledPlugins });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
    },
  });
  const uploadImage = useMutation({
    mutationFn: ({ fieldKey, file }: { fieldKey: string; file: File }) =>
      api.uploadAdminPluginConfigImage(plugin.id, fieldKey, file),
    onSuccess: (_result, { fieldKey }) => {
      setUploadedImageFields((current) => ({ ...current, [fieldKey]: true }));
      setImageUploadErrors((current) => ({ ...current, [fieldKey]: "" }));
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminPlugins });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminInstalledPlugins });
    },
    onError: (error, { fieldKey }) => {
      setImageUploadErrors((current) => ({ ...current, [fieldKey]: error.message }));
    },
  });

  const renderField = (field: AdminPluginConfigField) => {
    if (detailFieldKeys.has(field.key)) return null;
    const id = configFieldDomId(plugin.id, field);
    const pair = pairs.get(field.key);
    if (pair) {
      const selected = configStringValue(values, field.key);
      const gateEnabled = !pair.gate || values[pair.gate.key] === true;
      const detailId = configFieldDomId(plugin.id, pair.detail, true);
      const detailSensitive = isSensitiveConfigField(pair.detail);
      return (
        <Fragment key={field.key}>
          <label htmlFor={id}>
            {field.label}
            <LuxSelect id={id} value={selected} options={field.options ?? []} placeholder={field.required ? "请选择" : "可选"} disabled={!gateEnabled} onChange={(next) => updateField(field, next)} aria-label={field.label} />
            {field.description ? <small>{field.description}</small> : null}
          </label>
          {selected === pair.customOption.value ? (
            <label htmlFor={detailId}>
              {pair.detail.label}
              <LuxTextField
                id={detailId}
                type={pair.detail.type === "password" ? "password" : "url"}
                value={configStringValue(values, pair.detail.key)}
                disabled={!gateEnabled}
                onChange={(event) => updateField(pair.detail, event.target.value)}
                placeholder={detailSensitive
                  ? (plugin.configured ? "留空保留已保存的地址" : "https://example.com")
                  : "https://example.com"}
                autoComplete={pair.detail.type === "password" ? "new-password" : "url"}
              />
              {pair.detail.description ? <small>{pair.detail.description}</small> : null}
            </label>
          ) : null}
        </Fragment>
      );
    }
    if (field.type === "toggle") {
      return <LuxSwitch key={field.key} id={id} className="lux-admin-plugin-toggle" checked={values[field.key] === true} onChange={(event) => updateField(field, event.target.checked)} label={<><strong>{field.label}</strong></>} description={field.description ?? undefined} />;
    }
    if (field.type === "image") {
      const savedAsset = plugin.configValues?.[field.key];
      const hasUploadedImage = uploadedImageFields[field.key] === true || isUploadedPluginImage(savedAsset);
      return (
        <label className="lux-admin-plugin-image-field" htmlFor={id} key={field.key}>
          <strong>{field.label}</strong>
          <input
            id={id}
            type="file"
            accept="image/jpeg,image/png,image/webp,.jpg,.jpeg,.png,.webp"
            aria-label={`${field.label}（上传后立即替换旧图）`}
            disabled={uploadImage.isPending}
            onChange={(event) => {
              const input = event.currentTarget;
              const file = input.files?.[0];
              input.value = "";
              if (!file) return;
              if (file.size > MAX_PLUGIN_IMAGE_UPLOAD_BYTES) {
                setImageUploadErrors((current) => ({
                  ...current,
                  [field.key]: "图片不能超过 5 MiB；原有图片保持不变。",
                }));
                return;
              }
              if (file.type && !LOGIN_BACKGROUND_IMAGE_TYPES.has(file.type)) {
                setImageUploadErrors((current) => ({
                  ...current,
                  [field.key]: "仅支持 JPEG、PNG 或 WebP；原有图片保持不变。",
                }));
                return;
              }
              setImageUploadErrors((current) => ({ ...current, [field.key]: "" }));
              uploadImage.mutate({ fieldKey: field.key, file });
            }}
          />
          {field.description ? <small>{field.description}</small> : null}
          <small>上传成功会立即替换服务器托管图片；展示来源和许可确认仍需单独保存。</small>
          <span className="lux-admin-plugin-image-status" role="status" aria-live="polite">
            {uploadImage.isPending && uploadImage.variables?.fieldKey === field.key
              ? "正在上传…"
              : hasUploadedImage ? "已上传 1 张；选择新图可替换旧图。" : "尚未上传自定义图片。"}
          </span>
          {imageUploadErrors[field.key] ? <span className="lux-error-copy" role="alert">{imageUploadErrors[field.key]}</span> : null}
        </label>
      );
    }
    if (field.type === "select") {
      const value = values[field.key];
      return (
        <label key={field.key} htmlFor={id}>
          {field.label}
          {field.multiple ? (
            <LuxSelect id={id} multiple value={Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : []} options={field.options ?? []} onChange={(next) => updateField(field, next)} aria-label={field.label} />
          ) : (
            <LuxSelect id={id} value={typeof value === "string" ? value : ""} options={field.options ?? []} placeholder={field.required ? "请选择" : "可选"} onChange={(next) => updateField(field, next)} aria-label={field.label} />
          )}
          {field.description ? <small>{field.description}</small> : null}
        </label>
      );
    }
    if (field.type === "textarea") {
      return (
        <label key={field.key} htmlFor={id}>
          {field.label}
          <LuxTextarea id={id} value={configStringValue(values, field.key)} required={field.required} onChange={(event) => updateField(field, event.target.value)} />
          {field.description ? <small>{field.description}</small> : null}
        </label>
      );
    }
    if (field.type === "number") {
      const value = values[field.key];
      return (
        <label key={field.key} htmlFor={id}>
          {field.label}
          <LuxTextField
            id={id}
            type="number"
            min={field.minimum ?? undefined}
            max={field.maximum ?? undefined}
            step={1}
            value={typeof value === "number" && Number.isFinite(value) ? value : ""}
            required={field.required}
            onChange={(event) => {
              const raw = event.target.value;
              updateField(field, raw.trim() === "" ? "" : Number(raw));
            }}
          />
          {field.description ? <small>{field.description}</small> : null}
        </label>
      );
    }
    const sensitive = isSensitiveConfigField(field);
    const urlField = looksLikeUrlField(field);
    return (
      <label key={field.key} htmlFor={id}>
        {field.label}
        <LuxTextField
          id={id}
          type={field.type === "password" ? "password" : urlField ? "url" : "text"}
          value={configStringValue(values, field.key)}
          onChange={(event) => updateField(field, event.target.value)}
          placeholder={sensitive
            ? (field.type === "password"
              ? (field.required ? (plugin.configured ? "已配置，留空保留当前凭据" : "请输入凭据") : "留空使用插件默认凭据")
              : "留空保留已保存的地址")
            : undefined}
          autoComplete={field.type === "password" ? "new-password" : urlField ? "url" : undefined}
          required={sensitive ? field.required && !plugin.configured : field.required}
        />
        {field.description ? <small>{field.description}</small> : null}
      </label>
    );
  };

  return (
    <form className="lux-admin-plugin-dialog-form" autoComplete="off" onSubmit={(event) => { event.preventDefault(); if (!requiredMissing) save.mutate(); }}>
      {plugin.configFields.map(renderField)}
      <p>{plugin.capabilities?.includes("login_background.get") ? "展示来源与许可确认需要保存配置；自定义图片上传后会立即替换托管图片。" : `${plugin.configFields[0]?.description ?? "插件配置"} 当前：${availabilityLabel(plugin.configSource)}。`}</p>
      <div className="lux-admin-plugin-dialog-actions">
        <LuxButton tone="secondary" type="button" onClick={onClose}>取消</LuxButton>
        <LuxButton tone="primary" type="submit" disabled={save.isPending || uploadImage.isPending || requiredMissing}><Save size={15} /> {save.isPending ? "保存中…" : "保存配置"}</LuxButton>
      </div>
      {save.error ? <span className="lux-error-copy" role="alert">{save.error.message}</span> : null}
    </form>
  );
}
