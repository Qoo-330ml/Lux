import type { AdminPlugin, AdminPluginConfigField } from "../../../lib/api/types";
import { LuxSelectField, LuxSwitch, LuxTextarea, LuxTextField } from "../../../components/ui";
import { fieldValue } from "./helpers";

export function NotificationConfigFields({ plugin, values, onChange }: { plugin: AdminPlugin; values: Record<string, unknown>; onChange: (values: Record<string, unknown>) => void }) {
  const fields = plugin.configFields.filter((field) => field.key !== "secret");
  if (fields.length === 0) return null;
  return (
    <fieldset className="lux-notification-section lux-notification-config">
      <legend>通知器配置</legend>
      <div className="lux-notification-config-grid">
        {fields.map((field) => (
          <ConfigField key={field.key} field={field} value={fieldValue(field, values)} onChange={(value) => onChange({ ...values, [field.key]: value })} />
        ))}
      </div>
    </fieldset>
  );
}

function ConfigField({ field, value, onChange }: { field: AdminPluginConfigField; value: unknown; onChange: (value: unknown) => void }) {
  const id = `notification-config-${field.key}`;
  const description = field.description ? <small>{field.description}</small> : null;
  if (field.type === "toggle") {
    return (
      <LuxSwitch
        className="lux-admin-toggle lux-notification-config-toggle"
        id={id}
        checked={Boolean(value)}
        onChange={(event) => onChange(event.target.checked)}
        label={field.label}
        description={field.description}
      />
    );
  }
  if (field.type === "select") {
    return (
      <label htmlFor={id}>
        {field.label}
        <LuxSelectField
          id={id}
          name={id}
          multiple={field.multiple}
          required={field.required}
          placeholder={field.required ? "请选择" : "未设置（默认）"}
          value={field.multiple ? (Array.isArray(value) ? value.map(String) : []) : String(value ?? "")}
          onChange={(event) => onChange(field.multiple ? Array.from(event.target.selectedOptions, (option) => option.value) : event.target.value)}
        >
          {!field.multiple && !field.required ? <option value="">未设置（默认）</option> : null}
          {field.options?.map((option) => <option key={option.value} value={option.value}>{option.label}</option>)}
        </LuxSelectField>
        {description}
      </label>
    );
  }
  if (field.type === "textarea") {
    return (
      <label htmlFor={id}>
        {field.label}
        <LuxTextarea id={id} name={id} value={value == null ? "" : String(value)} required={field.required} onChange={(event) => onChange(event.target.value)} />
        {description}
      </label>
    );
  }
  return (
    <label htmlFor={id}>
      {field.label}
      <LuxTextField
        id={id}
        name={id}
        type={field.type === "password" ? "password" : field.type === "number" ? "number" : "text"}
        value={value == null ? "" : String(value)}
        min={field.minimum ?? undefined}
        max={field.maximum ?? undefined}
        step={field.type === "number" ? 1 : undefined}
        required={field.required}
        onChange={(event) => {
          if (field.type !== "number") {
            onChange(event.target.value);
            return;
          }
          const raw = event.target.value.trim();
          if (raw === "") {
            onChange("");
            return;
          }
          const parsed = Number(raw);
          onChange(Number.isFinite(parsed) ? parsed : "");
        }}
      />
      {description}
    </label>
  );
}
