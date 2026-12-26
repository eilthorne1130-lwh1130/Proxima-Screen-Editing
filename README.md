# Proxima 截图编辑（Proxima-Screen-editing）

独立运行的 Linux Wayland 截图编辑工具。新截图保存到磁盘后自动打开冻结画面，直接框选、裁剪、用彩色画笔标注，然后复制到剪贴板或保存。

- 自动检测截图目录中的新 PNG，无需绑定截图快捷键，也不监听合成器事件
- 框选后编辑工具栏紧贴选区下方显示
- 6 种画笔颜色、3 档线宽、撤销/重做
- 原生莫奈取色：界面配色从当前截图内容实时提取，不依赖或修改 Quickshell 配置
- 独立后台 + 系统托盘，QML 界面内嵌在二进制中

![画笔标注实际界面](docs/screenshots/pen-annotations.png)

## 实际截图

以下均为当前版本运行时的实际界面截图。

### 框选裁剪

![框选裁剪实际界面](docs/screenshots/crop-selection.png)

拖动框选后，选区边框、8 个调整手柄和尺寸提示立即出现，编辑工具栏紧贴在选区正下方。空间不足时工具栏会自动翻到选区的上方或放进选区内；拖动「重置」可恢复整张图片。

### 画笔标注

![画笔标注实际界面](docs/screenshots/pen-annotations.png)

切换到画笔后可以直接在选区上涂画。工具栏依次是：裁剪 / 画笔、6 个颜色、线宽 2 / 4 / 8、撤销 / 重做、复制、保存、关闭。

## 快速开始

### 1. 安装

在仓库目录执行：

```sh
./install.sh
```

脚本会编译 release 并安装到 `~/.local`：

- 可执行文件：`~/.local/bin/Proxima-Screen-editing`
- 桌面入口：`~/.local/share/applications/proxima-screen-editing.desktop`
- 图标：`~/.local/share/icons/hicolor/`
- XDG 自启动入口：`~/.config/autostart/proxima-screen-editing-watch.desktop`

脚本默认会在安装完成后启动后台（如果后台原本在运行，则用新版本重启），并安装 XDG 自启动入口，下次登录也会自动启动。桌面入口写的是可执行文件的绝对路径，登录会话的 `PATH` 里没有 `~/.local/bin` 时也能从应用菜单启动。

### 2. 启动后台

通常不需要手动执行：`./install.sh` 已在安装完成后启动后台，并安装了登录自启动入口。如果使用了 `--no-restart`、`sudo` 安装，或后台被手动退出，可执行：

```sh
Proxima-Screen-editing watch
```

后台运行后会注册系统托盘并开始监听截图目录。

### 3. 截图后直接编辑

正常使用 Niri 截图（例如 `Print` 键），截图保存到 `~/Pictures/Screenshots` 后，编辑器会自动打开冻结画面：

1. 直接拖动鼠标框选要保留的区域。
2. 选区下方出现工具栏，按 `B` 或点击画笔图标开始标注；按 `C` 或点击裁剪图标可继续调整选区。
3. 点击「复制」复制到剪贴板，或点击「保存」写回截图文件；按 `Esc` 取消不会改动原图。

也可以随时手动抓取当前屏幕：

```sh
Proxima-Screen-editing capture
```

或者左键点击系统托盘图标；右键托盘菜单提供「截取屏幕」「取消当前编辑」「退出」。

## 怎么用

### 操作一览

| 操作 | 界面操作 | 快捷键 |
| --- | --- | --- |
| 框选 / 调整选区 | 裁剪工具下拖动框选；拖动 8 个手柄调整；拖选区内移动 | `C` 切到裁剪工具 |
| 重置选区 | 点击选区左上角尺寸提示旁的「重置」 | 无 |
| 画笔标注 | 点击画笔图标；点击色块和线宽 | `B` 切到画笔 |
| 选择颜色 | 工具栏 6 个色块（红、橙、绿、蓝、白、黑） | `1`–`6` |
| 选择线宽 | 工具栏 2 / 4 / 8 | 无 |
| 撤销 / 重做 | 工具栏撤销、重做按钮 | `Ctrl+Z` / `Ctrl+Shift+Z` 或 `Ctrl+Y` |
| 复制到剪贴板 | 点击「复制」 | `Ctrl+C` |
| 保存到文件 | 点击「保存」 | `Ctrl+S` |
| 显示 / 隐藏工具栏 | 无 | `Tab` |
| 取消本次编辑 | 点击右侧关闭按钮 | `Esc` |

未框选前只显示截图本身，不显示工具栏；开始拖动或提交选区后工具栏才会出现。

### 复制与保存

- **复制**：把裁剪后的选区连同画笔标注合成并写入系统剪贴板，校验 `image/png`；优先使用已配置的剪贴板后端（`copyq`、`wl-copy`）。
- **保存截图文件**：如果当前图片来自磁盘截图，会先确认原文件未被其他程序修改，然后原子替换原文件并保留原权限位；来自剪贴板或手动抓屏的图片，会在 `save_dir` 按 `filename_template` 生成不冲突的新文件。
- **取消或关闭**：不会改动原截图文件。
- 保存后的文件事件在 10 秒内会被忽略，不会立刻再次弹出编辑器。

### 自动检测规则

后台通过 Linux `inotify` 监听 `screenshot_dir`（默认与 `save_dir` 相同，即 `~/Pictures/Screenshots`）：

- 新 PNG 直接写入并关闭，或先写临时文件再重命名进目录，都会自动打开编辑器。
- 启动前已有的旧截图、隐藏文件、非 PNG、子目录里的文件、覆盖已有旧 PNG 都不会触发。
- 目录暂时不存在会自动重试；目录被删除后重新创建会自动重新挂载监听。
- 仅复制到剪贴板的截图没有落盘，请使用托盘「截取屏幕」或 `Proxima-Screen-editing capture`。

### 命令行

```sh
Proxima-Screen-editing watch    # 启动后台（默认子命令）
Proxima-Screen-editing status   # 查看后台、截图目录监听与当前会话
Proxima-Screen-editing doctor   # 检查依赖、目录权限和剪贴板后端
Proxima-Screen-editing capture  # 立即抓取当前屏幕并打开编辑器
Proxima-Screen-editing quit     # 退出后台
```

### 系统托盘

后台运行时显示 StatusNotifierItem 托盘图标：

- 左键：立即抓取当前屏幕并打开编辑器
- 右键菜单：截取屏幕 / 取消当前编辑 / 退出

## 配置

配置文件位置：`$PROXIMA_CONFIG`；否则 `$XDG_CONFIG_HOME/proxima-screen-editing/config.toml`；否则 `~/.config/proxima-screen-editing/config.toml`。文件不存在时使用默认值。

```toml
# 截图文件保存/覆盖的目录（剪贴板或手动抓屏会在这里生成新文件）
save_dir = "~/Pictures/Screenshots"

# 自动监听的截图目录；省略时与 save_dir 相同
screenshot_dir = "~/Pictures/Screenshots"

# 仅支持 %Y %m %d %H %M %S %% 占位符，必须以 .png 结尾
filename_template = "Screenshot from %Y-%m-%d %H-%M-%S.png"

# 剪贴板后端顺序：copyq / quickshell / wl-copy
clipboard_backends = ["copyq", "wl-copy"]

# 渲染内嵌界面的命令
ui_command = "qs"
```

如果修改了 Niri 的 `screenshot-path`，把 `screenshot_dir` 设成同一目录即可。

常用环境变量：

| 变量 | 作用 |
| --- | --- |
| `PROXIMA_CONFIG` | 指定配置文件路径 |
| `PROXIMA_SAVE_DIR` | 覆盖 `save_dir` |
| `PROXIMA_SCREENSHOT_DIR` | 覆盖 `screenshot_dir` |
| `PROXIMA_CLIPBOARD_BACKENDS` | 逗号分隔的剪贴板后端顺序 |
| `PROXIMA_UI_COMMAND` | 覆盖 `ui_command` |

完整配置项和限制参数见 `Proxima-Screen-editing doctor` 或源码中的 `crates/proxima-app/src/config.rs`。

## 开机自启动

`./install.sh` 默认会为当前登录用户安装 XDG 自启动入口：

- 路径：`${XDG_CONFIG_HOME:-$HOME/.config}/autostart/proxima-screen-editing-watch.desktop`
- `Exec` 写入可执行文件的绝对路径并带上 `watch` 参数，不依赖登录会话的 `PATH`
- Niri 26.04 的 systemd 会话会启动 `xdg-desktop-autostart.target`（`niri.service` 已声明 `Wants=`），因此 Niri 下同样生效，无需在 `config.kdl` 中写 `spawn-at-startup`

使用 `./install.sh --no-autostart` 可以跳过安装；`--destdir` 暂存安装和 `sudo` 安装不会写入当前用户的自启动目录。

如果旧版配置里仍有手动添加的 `spawn-at-startup "Proxima-Screen-editing" "watch"`，`install.sh` 会在安装自启动入口后移除该行（先备份为 `config.kdl.bak-proxima-autostart-*`），避免重复启动。

### Niri

截图快捷键保持使用 Niri 自己的截图功能（或你自己的截图命令），不要绑定到 Proxima。例如 Niri 26.04 的内置截图 UI：

```kdl
Mod+Shift+S { screenshot; }
```

截图会按 Niri 的 `screenshot-path` 保存（默认在 `~/Pictures/Screenshots`，与 Proxima 默认的 `screenshot_dir` 一致）；后台检测到新 PNG 后会自动打开编辑器。`capture` 仅作诊断/备用，不要绑定到快捷键，否则卸载 Proxima 后该快捷键会失效。

安装/卸载脚本只会在迁移旧自启动方式时移除精确匹配的 `spawn-at-startup "Proxima-Screen-editing" "watch"` 行，不会改动其他 Niri 配置。如果曾把快捷键绑定到 `Proxima-Screen-editing`，请改回 `screenshot;`（或你自己的截图命令）；`uninstall.sh` 发现残留引用时会打印行号和修复建议。

### 其他桌面环境

`./install.sh` 默认安装的 XDG 自启动入口对支持 XDG Autostart 的桌面环境同样适用。若使用 `--no-autostart`、`sudo` 或打包安装，可手动创建 `${XDG_CONFIG_HOME:-$HOME/.config}/autostart/proxima-screen-editing-watch.desktop`：

```ini
[Desktop Entry]
Type=Application
Name=Proxima 截图编辑后台
Exec="/home/你的用户名/.local/bin/Proxima-Screen-editing" watch
TryExec=/home/你的用户名/.local/bin/Proxima-Screen-editing
Terminal=false
X-GNOME-Autostart-enabled=true
```

`Exec` 请换成你机器上的绝对路径（这样即使 `~/.local/bin` 不在登录会话的 `PATH` 中也能启动）。

## 依赖

- 运行：Linux Wayland 桌面、`qs`（Quickshell，仅渲染内嵌界面，不读取 Quickshell 配置）、`grim`（手动抓屏）
- 剪贴板：`wl-copy`、`wl-paste`（可选用 `copyq` 保留历史）
- 可选：`niri`（识别当前焦点输出；缺少时抓取默认输出）、`notify-send`（失败通知）
- 构建：Rust 1.89+ 与 Cargo

运行 `Proxima-Screen-editing doctor` 可以检查依赖、监听目录、保存目录和剪贴板后端。

## 安装选项与卸载

```sh
./install.sh --help      # 查看全部安装选项
./uninstall.sh           # 停止后台并卸载
```

安装脚本常用选项：

- `--prefix DIR`：安装前缀，默认 `~/.local`；所有路径参数必须为绝对路径
- `--binary FILE`：安装已编译的可执行文件，不调用 cargo
- `--no-build`：不调用 cargo，使用 `target/release/Proxima-Screen-editing`
- `--no-autostart`：不安装 XDG 自启动入口（默认安装到用户配置目录，`--destdir` 与 `sudo` 安装会跳过）
- `--no-restart`：安装完成后不自动启动或重新启动后台（原后台若在运行会先停止）
- `--bindir` / `--datadir` / `--destdir`（或 `DESTDIR`）：自定义目录或用于打包暂存

系统级安装建议先以当前用户构建，再安装构建产物：

```sh
cargo build --release --locked -p proxima-screen-editing
sudo ./install.sh --prefix /usr/local --no-build
sudo ./uninstall.sh --prefix /usr/local
```

后台以登录用户身份运行，root 无法访问用户的 `$XDG_RUNTIME_DIR`；使用 sudo 安装或卸载前，请先由该用户执行 `Proxima-Screen-editing quit`，安装完成后再由该用户启动后台。

`uninstall.sh` 删除本应用安装的可执行文件、桌面入口、图标、XDG 自启动入口（`proxima-screen-editing-watch.desktop`）以及旧版精确匹配的 Niri `spawn-at-startup "Proxima-Screen-editing" "watch"` 行（先备份），不会删除用户配置、截图、其他桌面自启动文件或 Niri 的其余配置。如果 Niri 配置仍引用 `Proxima-Screen-editing`（例如把截图快捷键绑定到 `capture`），脚本会打印残留引用的行号和修复建议，但不会自动改写快捷键绑定。如果无法确认后台已停止，卸载会中止并保留已安装文件。

## 常见问题

- **卸载后截图快捷键没反应？** 检查 `~/.config/niri/config.kdl` 是否仍把快捷键绑定到 `Proxima-Screen-editing`；改为 Niri 原生 `screenshot;`，保存后 Niri 会自动重载配置（旧的自启动行若为精确匹配会在安装/卸载时自动清理）。
- **截图后没有自动弹出编辑器？** 用 `Proxima-Screen-editing status` 确认「截图目录监听」为已连接且路径正确；检查截图是否为可见 `.png` 且写入的是监听目录。仅复制到剪贴板的截图请用 `capture` 或托盘抓屏。
- **没有托盘图标？** 桌面环境需要支持 StatusNotifierItem；没有托盘时仍可通过 `Proxima-Screen-editing capture` 抓屏和使用全部编辑功能。
- **怎么更换截图目录？** 设置 `screenshot_dir`（也可用 `PROXIMA_SCREENSHOT_DIR`），保存新文件时使用的目录由 `save_dir` 控制。
- **没有 `niri` 命令可以用吗？** 可以；手动抓屏会使用 `grim` 抓取默认输出。

## 许可证

MIT
