/**
 * 判断点击事件是否命中卡片内部的交互控件（按钮、输入框、下拉框、开关、弹窗等），
 * 命中时忽略卡片级“进入文件夹”跳转，避免误触。
 */
export function shouldIgnoreCardClick(
  target: EventTarget | null,
  currentTarget: EventTarget | null,
): boolean {
  if (!(target instanceof Element)) return false
  if (currentTarget instanceof Element && !currentTarget.contains(target)) {
    return true
  }
  const interactive = target.closest(
    'button, a, input, select, textarea, label, [role="button"], [role="combobox"], [role="listbox"], [role="option"], [role="switch"], [role="menu"], [role="menuitem"], [data-stop-card-click="true"]',
  )
  return Boolean(interactive && interactive !== currentTarget)
}
