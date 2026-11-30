# 对话框留在应用窗口内，装饰语义由应用自己拥有

波特率对话框与「关于 XCOM」都是应用窗口**内部**自绘的浮动对话框，不是独立的系统窗口。我们决定保持这个形态：不开多视口、不要原生装饰，代价是关闭按钮的位置要由应用自己决定——因此对话框向平台层要 `button_layout()`（gpui 在 Linux 上经 XDG Desktop Portal 读取 GNOME 的 `button-layout`，并在设置变化时通知窗口），据此把关闭按钮放左或放右，而不是硬编码一个位置，也不再自己 spawn `gsettings`。

## Considered Options

- **改成独立的系统窗口（多视口 / 原生装饰）**：能白拿系统的按钮布局、拖动与缩放行为，但要多视口支持，还要把现有 UI 状态镜像到新窗口里，且各平台的原生行为差异都要重测。当前两个对话框都很小，成本与收益不成比例。
- **固定把关闭按钮放左侧**（GNOME 默认）：实现最省，但用户在 GNOME Tweaks 里把按钮改回右侧后就不跟随了，而这条需求的出发点恰恰是「跟随系统」。
- **通过 XDG Desktop Portal 的 `org.freedesktop.portal.Settings` 读设置**：在 Flatpak 沙盒里也能读到（`sctk-adwaita` 走的就是这条）。这条最终成了现实——gpui 的 Linux 平台层已经这么读并推送变化，应用只需调用 `App::button_layout()`，不必自己维护 D-Bus 客户端或 spawn `gsettings`。

## Consequences

- 只在 Linux 上探测；Windows / macOS 的关闭按钮固定在右侧，与本机原生习惯一致，也没有本机可验证的对照。
- 布局值来自平台层（`App::button_layout()`），由窗口的 `observe_button_layout_changed` 推送更新，因此改 GNOME 按钮布局后对话框的下一次打开就会跟随，不需要重启应用。
- 平台没有该设置时退回右侧（gpui 的 `WindowButtonLayout` 默认三元组），也就是当前的行为。
- egui 0.36 的内建标题栏把关闭按钮硬编码在右侧且**没有镜像开关**，所以「关于 XCOM」也必须改用自绘标题栏；两个对话框共用同一个头部实现，否则同一应用里两个对话框的按钮位置会互相矛盾。
