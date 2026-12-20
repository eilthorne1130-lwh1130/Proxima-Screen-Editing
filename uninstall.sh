#!/usr/bin/env bash
# 停止后台并卸载 Proxima-Screen-editing 的已安装文件。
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
用法：./uninstall.sh [选项]

停止运行中的后台，并卸载 Proxima-Screen-editing 的可执行文件、桌面入口和图标。
用户配置、截图、桌面自启动文件与合成器配置不会被删除。

选项：
  --prefix DIR     安装前缀（默认：$HOME/.local，需与安装时一致；必须为绝对路径，支持 ~）
  --bindir DIR     可执行文件目录（默认：PREFIX/bin，必须为绝对路径）
  --datadir DIR    数据目录（默认：PREFIX/share，必须为绝对路径）
  --destdir DIR    暂存根目录（必须为绝对路径；打包/测试用，不操作后台与桌面缓存；也支持环境变量 DESTDIR）
  -h, --help       显示本帮助

示例：
  ./uninstall.sh
  sudo ./uninstall.sh --prefix /usr/local
  DESTDIR=/tmp/pkg ./uninstall.sh --prefix /usr

注意：后台以登录用户身份运行；sudo 卸载系统前缀前，请先以该用户执行
`Proxima-Screen-editing quit`（root 无法访问用户运行目录）。
若无法确认后台已停止，脚本会中止卸载并保留已安装文件。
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

install_binary="$(stage_path "${bindir%/}/$APP_NAME")"
install_desktop="$(stage_path "${datadir%/}/applications/$APP_ID.desktop")"
install_svg="$(stage_path "${datadir%/}/icons/hicolor/scalable/apps/$APP_ID.svg")"

icon_dest_files=()
for size in "${ICON_SIZES[@]}"; do
  icon_dest_files+=("$(stage_path "${datadir%/}/icons/hicolor/${size}x${size}/apps/$APP_ID.png")")
done

removal_files=("$install_binary" "$install_desktop" "$install_svg" "${icon_dest_files[@]}")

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

# Refuse to stop the daemon if any existing install file cannot be removed.
preflight_removal() {
  local path dir
  for path in "${removal_files[@]}"; do
    if [[ -e "$path" || -L "$path" ]]; then
      if [[ -d "$path" && ! -L "$path" ]]; then
        continue
      fi
      dir="$(dirname -- "$path")"
      [[ -w "$dir" ]] || die "无法删除（目录不可写）：$path；未停止后台，未删除任何文件"
    fi
  done
}

preflight_removal

daemon_tracking=1
if [[ "$staged" -eq 1 ]]; then
  daemon_tracking=0
elif [[ "$EUID" -eq 0 ]]; then
  daemon_tracking=0
  if [[ -x "$install_binary" ]]; then
    warn "以 root 运行，无法确认登录用户的后台是否已停止；本次不会自动停止后台。请先由该用户执行 \"$APP_NAME quit\"。"
  fi
fi

if [[ "$daemon_tracking" -eq 1 && -x "$install_binary" ]]; then
  probe_status
  case "$PROBE_RC" in
    0)
      stop_daemon || die "$STOP_ERROR；未删除任何已安装文件"
      ;;
    3)
      ;;
    *)
      die "无法确定后台状态（status 退出码 $PROBE_RC）：$PROBE_OUTPUT；未删除任何已安装文件，请确认 XDG_RUNTIME_DIR 或先运行 \"$APP_NAME quit\""
      ;;
  esac
fi

removed=0
missing=0
remove_file() {
  local path="$1"
  if [[ -L "$path" || -e "$path" ]]; then
    if [[ -d "$path" && ! -L "$path" ]]; then
      warn "跳过目录（不是本应用安装的文件）：$path"
      return 0
    fi
    rm -f -- "$path" || die "无法删除文件：$path"
    info "已删除：$path"
    removed=$((removed + 1))
  else
    missing=$((missing + 1))
  fi
}

for path in "${removal_files[@]}"; do
  remove_file "$path"
done

refresh_caches() {
  [[ "$staged" -eq 0 ]] || return 0
  local apps_dir="${datadir%/}/applications"
  local icon_root="${datadir%/}/icons/hicolor"
  if [[ -d "$apps_dir" ]] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$apps_dir" >/dev/null 2>&1 || warn "更新桌面数据库失败（可忽略）"
  fi
  if [[ -d "$icon_root" ]] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "$icon_root" >/dev/null 2>&1 || warn "更新图标缓存失败（可忽略）"
  fi
}
refresh_caches

if [[ "$removed" -eq 0 ]]; then
  info "未找到已安装的 $APP_NAME 文件（可能已卸载，或安装时使用了不同的前缀/目录）。"
else
  info "已卸载 $APP_NAME：删除 $removed 个文件。"
fi
if [[ "$missing" -gt 0 ]]; then
  info "另有 $missing 个安装文件本来就不存在。"
fi
info "已保留用户配置、截图、桌面自启动文件和合成器配置。"
