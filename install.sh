#!/usr/bin/env bash
# 编译并安装 Proxima-Screen-editing 到用户或系统前缀。
set -euo pipefail

APP_NAME="Proxima-Screen-editing"
APP_ID="proxima-screen-editing"
ICON_SIZES=(16 22 24 32 48 64 128 256)
WAIT_TIMEOUT_SECONDS=5
WAIT_POLL_ITERATIONS=100
WAIT_POLL_INTERVAL=0.05

die() {
  printf '错误：%s\n' "$*" >&2
  exit 1
}

warn() {
  printf '警告：%s\n' "$*" >&2
}

info() {
  printf '%s\n' "$*"
}

usage() {
  cat <<'EOF'
用法：./install.sh [选项]

编译（默认）并安装 Proxima-Screen-editing 可执行文件、桌面入口和图标。

选项：
  --prefix DIR     安装前缀（默认：$HOME/.local；必须为绝对路径，支持 ~）
  --bindir DIR     可执行文件目录（默认：PREFIX/bin，必须为绝对路径）
  --datadir DIR    数据目录（默认：PREFIX/share，必须为绝对路径）
  --destdir DIR    暂存根目录（必须为绝对路径；打包/测试用，不操作后台与桌面缓存；也支持环境变量 DESTDIR）
  --binary FILE    安装指定的已编译可执行文件，不调用 cargo
  --no-build       不调用 cargo，使用 target/release/Proxima-Screen-editing
  --no-restart     若后台原本在运行，安装完成后不重新启动它
  -h, --help       显示本帮助

示例：
  ./install.sh
  cargo build --release --locked -p proxima-screen-editing
  sudo ./install.sh --prefix /usr/local --no-build
  DESTDIR=/tmp/pkg ./install.sh --prefix /usr

注意：后台以登录用户身份运行；sudo 安装系统前缀前，请先以该用户执行
`Proxima-Screen-editing quit`，安装完成后再由该用户重新启动后台。
若无法确认后台状态，脚本会中止安装而不替换可执行文件。
EOF
}

expand_tilde() {
  local p="$1"
  case "$p" in
    '~'|'~/'*)
      [[ -n "${HOME:-}" ]] || die "未设置 HOME，无法展开 '~'：$p"
      [[ "$HOME" == /* ]] || die "HOME 必须是绝对路径：$HOME"
      local home="${HOME%/}"
      if [[ "$p" == '~' ]]; then
        printf '%s\n' "${home:-/}"
      else
        printf '%s/%s\n' "$home" "${p#\~/}"
      fi
      ;;
    *)
      printf '%s\n' "$p"
      ;;
  esac
}

strip_trailing() {
  local p="$1"
  while [[ "$p" != "/" && "$p" == */ ]]; do
    p="${p%/}"
  done
  printf '%s\n' "$p"
}

stage_path() {
  printf '%s%s\n' "$destdir" "$1"
}

prefix=""
bindir=""
datadir=""
destdir="${DESTDIR:-}"
destdir_from_arg=0
binary=""
no_build=0
no_restart=0

while (($# > 0)); do
  arg="$1"
  shift
  case "$arg" in
    --prefix)
      (($# > 0)) && [[ -n "$1" ]] || die "--prefix 需要非空参数"
      prefix="$1"
      shift
      ;;
    --prefix=*)
      prefix="${arg#*=}"
      [[ -n "$prefix" ]] || die "--prefix 需要非空参数"
      ;;
    --bindir)
      (($# > 0)) && [[ -n "$1" ]] || die "--bindir 需要非空参数"
      bindir="$1"
      shift
      ;;
    --bindir=*)
      bindir="${arg#*=}"
      [[ -n "$bindir" ]] || die "--bindir 需要非空参数"
      ;;
    --datadir)
      (($# > 0)) && [[ -n "$1" ]] || die "--datadir 需要非空参数"
      datadir="$1"
      shift
      ;;
    --datadir=*)
      datadir="${arg#*=}"
      [[ -n "$datadir" ]] || die "--datadir 需要非空参数"
      ;;
    --destdir)
      (($# > 0)) && [[ -n "$1" ]] || die "--destdir 需要非空参数"
      destdir="$1"
      destdir_from_arg=1
      shift
      ;;
    --destdir=*)
      destdir="${arg#*=}"
      [[ -n "$destdir" ]] || die "--destdir 需要非空参数"
      destdir_from_arg=1
      ;;
    --binary)
      (($# > 0)) && [[ -n "$1" ]] || die "--binary 需要非空参数"
      binary="$1"
      shift
      ;;
    --binary=*)
      binary="${arg#*=}"
      [[ -n "$binary" ]] || die "--binary 需要非空参数"
      ;;
    --no-build)
      no_build=1
      ;;
    --no-restart)
      no_restart=1
      ;;
    --)
      (($# == 0)) || die "不接受位置参数：$*"
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      die "未知选项：$arg（使用 --help 查看帮助）"
      ;;
    *)
      die "不接受位置参数：$arg"
      ;;
  esac
done

if [[ -z "$prefix" && (-z "$bindir" || -z "$datadir") ]]; then
  [[ -n "${HOME:-}" ]] || die "未设置 HOME，无法确定默认安装前缀；请使用 --prefix，或同时指定 --bindir 与 --datadir"
  [[ "$HOME" == /* ]] || die "HOME 必须是绝对路径：$HOME"
  prefix="${HOME%/}/.local"
fi
if [[ -n "$prefix" ]]; then
  prefix="$(strip_trailing "$(expand_tilde "$prefix")")"
  [[ "$prefix" == /* ]] || die "安装前缀必须是绝对路径：$prefix"
fi

if [[ -z "$bindir" ]]; then
  bindir="${prefix%/}/bin"
else
  bindir="$(strip_trailing "$(expand_tilde "$bindir")")"
  [[ "$bindir" == /* ]] || die "--bindir 必须是绝对路径：$bindir"
fi

if [[ -z "$datadir" ]]; then
  datadir="${prefix%/}/share"
else
  datadir="$(strip_trailing "$(expand_tilde "$datadir")")"
  [[ "$datadir" == /* ]] || die "--datadir 必须是绝对路径：$datadir"
fi

staged=0
if [[ "$destdir_from_arg" -eq 1 || -n "$destdir" ]]; then
  staged=1
  destdir="$(strip_trailing "$(expand_tilde "$destdir")")"
  [[ "$destdir" == /* ]] || die "--destdir/DESTDIR 必须是绝对路径：$destdir"
  [[ "$destdir" != "/" ]] || destdir=""
fi

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
DESKTOP_SRC="$ROOT/assets/$APP_ID.desktop"
SVG_SRC="$ROOT/assets/icons/$APP_ID.svg"

icon_src() {
  printf '%s/assets/icons/%s-%s.png\n' "$ROOT" "$APP_ID" "$1"
}

[[ -f "$DESKTOP_SRC" ]] || die "找不到桌面入口文件：$DESKTOP_SRC（请在源码仓库内运行本脚本）"
[[ -f "$SVG_SRC" ]] || die "找不到图标文件：$SVG_SRC（请在源码仓库内运行本脚本）"
for size in "${ICON_SIZES[@]}"; do
  src="$(icon_src "$size")"
  [[ -f "$src" ]] || die "找不到图标文件：$src（请在源码仓库内运行本脚本）"
done

cargo_target_binary() {
  local target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
  case "$target_dir" in
    /*) ;;
    *) target_dir="$ROOT/$target_dir" ;;
  esac
  printf '%s/release/%s\n' "$(strip_trailing "$target_dir")" "$APP_NAME"
}

if [[ -n "$binary" ]]; then
  binary="$(expand_tilde "$binary")"
  [[ -f "$binary" ]] || die "指定的可执行文件不存在：$binary"
  [[ -r "$binary" ]] || die "指定的可执行文件不可读：$binary"
elif [[ "$no_build" -eq 1 ]]; then
  binary="$(cargo_target_binary)"
  [[ -f "$binary" ]] || die "找不到已编译的可执行文件：$binary；请先运行 cargo build --release --locked -p proxima-screen-editing，或去掉 --no-build"
else
  command -v cargo >/dev/null 2>&1 || die "找不到 cargo；请安装 Rust 工具链，或使用 --binary 指定已编译文件"
  info "正在编译 release 版本…"
  (cd "$ROOT" && cargo build --release --locked -p proxima-screen-editing)
  binary="$(cargo_target_binary)"
  [[ -f "$binary" ]] || die "编译完成但找不到可执行文件：$binary"
fi

binary_dir="$(stage_path "${bindir%/}")"
desktop_dir="$(stage_path "${datadir%/}/applications")"
scalable_icon_dir="$(stage_path "${datadir%/}/icons/hicolor/scalable/apps")"
install_binary="$(stage_path "${bindir%/}/$APP_NAME")"
install_desktop="$(stage_path "${datadir%/}/applications/$APP_ID.desktop")"
install_svg="$(stage_path "${datadir%/}/icons/hicolor/scalable/apps/$APP_ID.svg")"
final_binary="${bindir%/}/$APP_NAME"

icon_dest_dirs=()
icon_dest_files=()
for size in "${ICON_SIZES[@]}"; do
  icon_dest_dirs+=("$(stage_path "${datadir%/}/icons/hicolor/${size}x${size}/apps")")
  icon_dest_files+=("$(stage_path "${datadir%/}/icons/hicolor/${size}x${size}/apps/$APP_ID.png")")
done

destination_dirs=("$binary_dir" "$desktop_dir" "$scalable_icon_dir" "${icon_dest_dirs[@]}")
destination_files=("$install_binary" "$install_desktop" "$install_svg" "${icon_dest_files[@]}")

desktop_tmp=""
binary_tmp=""

cleanup_tmp_files() {
  if [[ -n "$desktop_tmp" ]]; then
    rm -f -- "$desktop_tmp" || true
  fi
  if [[ -n "$binary_tmp" ]]; then
    rm -f -- "$binary_tmp" || true
  fi
  return 0
}
trap cleanup_tmp_files EXIT

preflight_destinations() {
  local dir path
  for dir in "${destination_dirs[@]}"; do
    if [[ -e "$dir" && ! -d "$dir" ]]; then
      die "安装目录路径不是目录：$dir"
    fi
    install -d -- "$dir" || die "无法创建安装目录：$dir"
    [[ -w "$dir" ]] || die "安装目录不可写：$dir"
  done
  for path in "${destination_files[@]}"; do
    if [[ -d "$path" && ! -L "$path" ]]; then
      die "目标路径是目录，无法安装：$path"
    fi
    if [[ -L "$path" && -d "$path" ]]; then
      die "目标路径是指向目录的符号链接，无法安装：$path"
    fi
  done
}

desktop_escape_exec() {
  local value="$1"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  value="${value//\`/\\\`}"
  value="${value//\$/\\\$}"
  value="${value//%/%%}"
  printf '%s\n' "$value"
}

desktop_escape_string() {
  local value="$1"
  value="${value//\\/\\\\}"
  printf '%s\n' "$value"
}

write_desktop_entry() {
  local dest="$1" target="$2"
  local exec_value try_value line wrote_exec=0 wrote_try=0
  exec_value="$(desktop_escape_exec "$target")"
  try_value="$(desktop_escape_string "$target")"
  desktop_tmp="${dest}.tmp.$$"
  : > "$desktop_tmp" || die "无法写入桌面入口：$desktop_tmp"
  while IFS= read -r line || [[ -n "$line" ]]; do
    case "$line" in
      Exec=*)
        printf 'Exec="%s"\n' "$exec_value" >> "$desktop_tmp"
        wrote_exec=1
        ;;
      TryExec=*)
        printf 'TryExec=%s\n' "$try_value" >> "$desktop_tmp"
        wrote_try=1
        ;;
      *)
        printf '%s\n' "$line" >> "$desktop_tmp"
        ;;
    esac
  done < "$DESKTOP_SRC"
  [[ "$wrote_exec" -eq 1 && "$wrote_try" -eq 1 ]] || die "桌面入口模板缺少 Exec/TryExec：$DESKTOP_SRC"
  chmod 644 -- "$desktop_tmp" || die "无法设置桌面入口权限：$desktop_tmp"
  mv -f -- "$desktop_tmp" "$dest" || die "无法安装桌面入口：$dest"
  desktop_tmp=""
}

# Exit codes of `Proxima-Screen-editing status`:
#   0 = daemon running, 3 = daemon not running / socket absent, other = error.
probe_status() {
  PROBE_RC=3
  PROBE_OUTPUT=""
  if [[ -x "$install_binary" ]]; then
    PROBE_RC=0
    PROBE_OUTPUT="$("$install_binary" status 2>&1)" || PROBE_RC=$?
  fi
}

STOP_ERROR=""
stop_daemon() {
  local start=$SECONDS
  local i
  probe_status
  if [[ "$PROBE_RC" -eq 3 ]]; then
    return 0
  fi
  if [[ "$PROBE_RC" -ne 0 ]]; then
    STOP_ERROR="无法查询后台状态（status 退出码 $PROBE_RC）：$PROBE_OUTPUT"
    return 1
  fi
  info "正在停止运行中的后台…"
  "$install_binary" quit >/dev/null 2>&1 || true
  for ((i = 0; i < WAIT_POLL_ITERATIONS; i++)); do
    probe_status
    if [[ "$PROBE_RC" -eq 3 ]]; then
      return 0
    fi
    ((SECONDS - start < WAIT_TIMEOUT_SECONDS)) || break
    sleep "$WAIT_POLL_INTERVAL"
  done
  if [[ "$PROBE_RC" -eq 0 ]]; then
    STOP_ERROR="运行中的后台未能在 ${WAIT_TIMEOUT_SECONDS} 秒内退出"
  else
    STOP_ERROR="无法确认后台是否已退出（status 退出码 $PROBE_RC）：$PROBE_OUTPUT"
  fi
  return 1
}

start_daemon() {
  if command -v setsid >/dev/null 2>&1; then
    setsid -f "$install_binary" watch >/dev/null 2>&1 </dev/null
  else
    nohup "$install_binary" watch >/dev/null 2>&1 </dev/null &
    disown 2>/dev/null || true
  fi
}

READY_ERROR=""
wait_for_daemon_ready() {
  local start=$SECONDS
  local i
  for ((i = 0; i < WAIT_POLL_ITERATIONS; i++)); do
    probe_status
    if [[ "$PROBE_RC" -eq 0 ]]; then
      return 0
    fi
    ((SECONDS - start < WAIT_TIMEOUT_SECONDS)) || break
    sleep "$WAIT_POLL_INTERVAL"
  done
  if [[ "$PROBE_RC" -eq 3 ]]; then
    READY_ERROR="后台在 ${WAIT_TIMEOUT_SECONDS} 秒内未就绪"
  else
    READY_ERROR="无法确认后台状态（status 退出码 $PROBE_RC）：$PROBE_OUTPUT"
  fi
  return 1
}

refresh_caches() {
  [[ "$staged" -eq 0 ]] || return 0
  local apps_dir="${datadir%/}/applications"
  local icon_root="${datadir%/}/icons/hicolor"
  if [[ -d "$apps_dir" ]] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$apps_dir" >/dev/null 2>&1 || warn "更新桌面数据库失败（不影响使用）"
  fi
  if [[ -d "$icon_root" ]] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "$icon_root" >/dev/null 2>&1 || warn "更新图标缓存失败（不影响使用）"
  fi
}

was_running=0
recover_failed_binary_install() {
  if [[ "$was_running" -eq 1 && "$daemon_tracking" -eq 1 && -x "$install_binary" ]]; then
    warn "正在尝试恢复原后台…"
    start_daemon
    if wait_for_daemon_ready; then
      warn "原后台已恢复运行（旧版本），可执行文件未被替换。"
    else
      warn "原后台未能自动恢复（$READY_ERROR）；请手动运行 $APP_NAME watch"
    fi
  fi
}

# Preflight every destination before touching a running daemon or any file.
preflight_destinations

daemon_tracking=1
if [[ "$staged" -eq 1 ]]; then
  daemon_tracking=0
elif [[ "$EUID" -eq 0 ]]; then
  daemon_tracking=0
  if [[ -x "$install_binary" ]]; then
    warn "以 root 运行，无法访问登录用户的后台；本次不会停止或重启后台。请先由该用户执行 \"$APP_NAME quit\"，安装后再重新启动。"
  fi
fi

if [[ "$daemon_tracking" -eq 1 ]]; then
  probe_status
  case "$PROBE_RC" in
    0)
      was_running=1
      ;;
    3)
      ;;
    *)
      die "无法确定后台状态（status 退出码 $PROBE_RC）：$PROBE_OUTPUT；未安装任何文件，请确认 XDG_RUNTIME_DIR 或先运行 \"$APP_NAME quit\""
      ;;
  esac
fi

# Install desktop entry and icons while the old daemon is still running.
write_desktop_entry "$install_desktop" "$final_binary"
install -D -T -m644 -- "$SVG_SRC" "$install_svg"
for idx in "${!ICON_SIZES[@]}"; do
  install -D -T -m644 -- "$(icon_src "${ICON_SIZES[$idx]}")" "${icon_dest_files[$idx]}"
done

if [[ "$was_running" -eq 1 ]]; then
  stop_daemon || die "$STOP_ERROR；未替换可执行文件"
fi

binary_tmp="${install_binary}.new.$$"
if ! install -T -m755 -- "$binary" "$binary_tmp"; then
  rm -f -- "$binary_tmp"
  binary_tmp=""
  recover_failed_binary_install
  die "安装可执行文件失败"
fi
if ! mv -f -- "$binary_tmp" "$install_binary"; then
  rm -f -- "$binary_tmp"
  binary_tmp=""
  recover_failed_binary_install
  die "替换可执行文件失败"
fi
binary_tmp=""

refresh_caches

if [[ "$was_running" -eq 1 && "$no_restart" -eq 0 ]]; then
  info "正在重新启动后台…"
  start_daemon
  if ! wait_for_daemon_ready; then
    die "文件已安装，但后台未能重新启动（$READY_ERROR）；请手动运行 \"$APP_NAME watch\""
  fi
fi

info "已安装 $APP_NAME："
printf '  可执行文件：%s\n' "$install_binary"
printf '  桌面入口：  %s\n' "$install_desktop"
printf '  图标目录：  %s\n' "$(stage_path "${datadir%/}/icons/hicolor")"

if [[ "$staged" -eq 0 ]]; then
  case ":${PATH:-}:" in
    *":$bindir:"*) ;;
    *) warn "目录 $bindir 不在当前 PATH 中；命令行需将其加入 PATH 后再运行 $APP_NAME（桌面入口已指向绝对路径）" ;;
  esac
  if [[ "$was_running" -eq 1 ]]; then
    if [[ "$no_restart" -eq 1 ]]; then
      info "后台已停止，且因指定 --no-restart 未重新启动。"
    else
      info "后台已使用新版本重新启动。"
    fi
  elif [[ "$daemon_tracking" -eq 1 ]]; then
    info "提示：后台当前未运行；可运行 \"$APP_NAME watch\" 或将其加入桌面自启动。"
  fi
fi
info "可使用 ./uninstall.sh 卸载（使用相同的 --prefix/--bindir/--datadir 选项）。"
