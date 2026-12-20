pragma Singleton
import QtQuick

// =============================================================================
//  Theme.qml - 截图编辑器内置的莫奈取色主题
//
//  调色板完全由本应用原生生成：Rust 后端从当前截图本身提取 23 个语义色，
//  随会话消息一并下发给界面，由 applyTokens() 应用；不读取任何外部配置或
//  quickshell 文件。未收到调色板（旧版后端/合成会话）时使用内置中性兜底。
//  颜色变化带平滑过渡，派生色全部实时跟随。
// =============================================================================
QtObject {
    id: theme

    // --- 23 semantic roles (native Monet palette; neutral dark fallback) -----
    property color background: "#0d0d0d"
    property color surface: "#151515"
    property color surfaceVariant: "#1b1b1b"
    property color surfaceElevated: "#212121"
    property color surfaceHover: "#1f1f1f"
    property color surfaceActive: "#262626"
    property color primary: "#a9a9a9"
    property color onPrimaryColor: "#0c0c0c"
    property color secondary: "#b6b6b6"
    property color tertiary: "#b2b2b2"
    property color accent: "#bababa"
    property color onAccentColor: "#0c0c0c"
    property color text: "#f0f0f0"
    property color textSecondary: "#c2c2c2"
    property color textMuted: "#9e9e9e"
    property color border: "#6c6c6c"
    property color borderStrong: "#7a7a7a"
    property color focus: "#bebebe"
    property color success: "#88be8f"
    property color warning: "#d0a665"
    property color error: "#ee9186"
    property color info: "#91b1da"
    property color scrim: Qt.rgba(0, 0, 0, 0.55)

    // --- state ----------------------------------------------------------------
    property string paletteSource: "fallback"   // "session" | "fallback"
    property var metrics: ({})
    property bool animationsEnabled: true
    property int transitionMs: 250
    property int _suppressDepth: 0

    readonly property int _duration: animationsEnabled && transitionMs > 0
        && _suppressDepth === 0 ? transitionMs : 0

    readonly property var tokenNames: [
        "background", "surface", "surfaceVariant", "surfaceElevated",
        "surfaceHover", "surfaceActive", "primary", "onPrimary", "secondary",
        "tertiary", "accent", "onAccent", "text", "textSecondary", "textMuted",
        "border", "borderStrong", "focus", "success", "warning", "error",
        "info", "scrim"
    ]

    property var _alphas: ({
        "background": 1.0, "surface": 1.0, "surfaceVariant": 1.0,
        "surfaceElevated": 1.0, "surfaceHover": 1.0, "surfaceActive": 1.0,
        "primary": 1.0, "onPrimary": 1.0, "secondary": 1.0, "tertiary": 1.0,
        "accent": 1.0, "onAccent": 1.0, "text": 1.0, "textSecondary": 1.0,
        "textMuted": 1.0, "border": 1.0, "borderStrong": 1.0, "focus": 1.0,
        "success": 1.0, "warning": 1.0, "error": 1.0, "info": 1.0,
        "scrim": 0.55
    })

    // --- typography / metrics (shared design tokens) -------------------------
    readonly property string fontFamilySans: "Noto Sans CJK SC"
    readonly property string fontFamilyMono: "JetBrainsMono Nerd Font"
    readonly property int fontSizeSmall: 11
    readonly property int fontSizeNumeric: 12
    readonly property int fontSizeNormal: 13
    readonly property int radiusSmall: 4
    readonly property int radiusNormal: 8
    readonly property int radiusLarge: 12
    readonly property int spacingSmall: 4
    readonly property int spacingNormal: 8
    readonly property int spacingLarge: 12
    readonly property int animFast: 150
    readonly property int animNormal: 250
    readonly property int animSlow: 400

    // --- derived chrome colors (bindings follow animated tokens) -------------
    readonly property color panelTop: mix(surface, primary, 0.14)
    readonly property color panelMiddle: mix(surface, primary, 0.045)
    readonly property color panelBottom: mix(surface, accent, 0.10)
    readonly property color panelBorder: withAlpha(primary, 0.32)
    readonly property color borderSubtle: withAlpha(border, 0.48)
    readonly property color topHighlight: withAlpha(text, 0.09)
    readonly property color selectionTint: mix(surfaceActive, primary, 0.10)
    readonly property color selectionTintHover: mix(surfaceActive, primary, 0.14)
    readonly property color selectionTintPressed: mix(surfaceActive, primary, 0.18)
    readonly property color badgeTop: mix(surfaceElevated, primary, 0.08)
    readonly property color badgeBorder: withAlpha(primary, 0.34)
    readonly property color tooltipFill: mix(surfaceElevated, background, 0.12)
    readonly property color dangerHover: mix(surface, error, 0.18)
    readonly property color dangerPressed: mix(surface, error, 0.28)
    readonly property color dangerBorder: withAlpha(error, 0.50)
    readonly property color handleHalo: withAlpha(background, 0.58)
    readonly property color selectionHalo: withAlpha(background, 0.72)
    readonly property color swatchBorder: withAlpha(text, 0.30)
    readonly property color shadowStrong: withAlpha(background, 0.60)
    readonly property color shadowSoft: withAlpha(background, 0.28)
    readonly property color imageShadowStrong: withAlpha(background, 0.55)
    readonly property color imageFrameStroke: withAlpha(text, 0.10)
    readonly property color badgeShadow: withAlpha(background, 0.50)
    readonly property color primaryHover: Qt.lighter(primary, 1.10)
    readonly property color primaryPressed: Qt.darker(primary, 1.08)
    readonly property color backdropTop: mix(background, primary, 0.07)
    readonly property color backdropBottom: mix(background, accent, 0.06)

    // --- helpers --------------------------------------------------------------
    function mix(base, tint, amount, alpha) {
        var a = Math.max(0, Math.min(1, amount));
        return Qt.rgba(
            base.r * (1 - a) + tint.r * a,
            base.g * (1 - a) + tint.g * a,
            base.b * (1 - a) + tint.b * a,
            alpha === undefined ? 1.0 : alpha);
    }

    function withAlpha(c, a) {
        return Qt.rgba(c.r, c.g, c.b, a);
    }

    function statusColor(kind) {
        if (kind === "success") return success;
        if (kind === "error") return error;
        return info;
    }

    function toastFill(kind) {
        return mix(surfaceElevated, statusColor(kind), 0.10);
    }

    function toastBorder(kind) {
        return withAlpha(statusColor(kind), 0.50);
    }

    function _propertyFor(name) {
        if (name === "onPrimary") return "onPrimaryColor";
        if (name === "onAccent") return "onAccentColor";
        return name;
    }

    function _validateToken(t) {
        if (!t || typeof t !== "object" || !Array.isArray(t.rgb) || t.rgb.length !== 3)
            return null;
        var r = Number(t.rgb[0]), g = Number(t.rgb[1]), b = Number(t.rgb[2]);
        if (!isFinite(r) || !isFinite(g) || !isFinite(b)
                || r < 0 || r > 255 || g < 0 || g > 255 || b < 0 || b > 255)
            return null;
        var a = (t.alpha === undefined || t.alpha === null) ? 1.0 : Number(t.alpha);
        if (!isFinite(a) || a < 0 || a > 1)
            return null;
        return { rgb: [Math.round(r), Math.round(g), Math.round(b)], alpha: a };
    }

    // Accepts either { tokens: { name: {rgb,alpha} } } (native ThemePalette)
    // or a flat token map. All 23 roles must be valid or the palette is
    // rejected atomically.
    function validatePalette(raw) {
        if (!raw || typeof raw !== "object")
            return null;
        var src = (raw.tokens && typeof raw.tokens === "object") ? raw.tokens : raw;
        var out = {};
        for (var i = 0; i < tokenNames.length; i++) {
            var name = tokenNames[i];
            var t = _validateToken(src[name]);
            if (!t)
                return null;
            out[name] = t;
        }
        return out;
    }

    function _applyNormalized(tokens, animate) {
        if (!animate)
            _suppressDepth += 1;
        var nextAlphas = {};
        for (var i = 0; i < tokenNames.length; i++) {
            var name = tokenNames[i];
            var t = tokens[name];
            var c = Qt.rgba(t.rgb[0] / 255.0, t.rgb[1] / 255.0, t.rgb[2] / 255.0, t.alpha);
            var prop = _propertyFor(name);
            if (theme[prop] !== c)
                theme[prop] = c;
            nextAlphas[name] = t.alpha;
        }
        _alphas = nextAlphas;
        if (!animate) {
            Qt.callLater(function() {
                theme._suppressDepth = Math.max(0, theme._suppressDepth - 1);
            });
        }
    }

    function _hexToken(hex, alpha) {
        var h = String(hex).replace("#", "");
        return {
            rgb: [parseInt(h.substring(0, 2), 16), parseInt(h.substring(2, 4), 16),
                  parseInt(h.substring(4, 6), 16)],
            alpha: alpha === undefined ? 1.0 : alpha
        };
    }

    function _fallbackTokens() {
        return {
            "background": _hexToken("#0d0d0d"),
            "surface": _hexToken("#151515"),
            "surfaceVariant": _hexToken("#1b1b1b"),
            "surfaceElevated": _hexToken("#212121"),
            "surfaceHover": _hexToken("#1f1f1f"),
            "surfaceActive": _hexToken("#262626"),
            "primary": _hexToken("#a9a9a9"),
            "onPrimary": _hexToken("#0c0c0c"),
            "secondary": _hexToken("#b6b6b6"),
            "tertiary": _hexToken("#b2b2b2"),
            "accent": _hexToken("#bababa"),
            "onAccent": _hexToken("#0c0c0c"),
            "text": _hexToken("#f0f0f0"),
            "textSecondary": _hexToken("#c2c2c2"),
            "textMuted": _hexToken("#9e9e9e"),
            "border": _hexToken("#6c6c6c"),
            "borderStrong": _hexToken("#7a7a7a"),
            "focus": _hexToken("#bebebe"),
            "success": _hexToken("#88be8f"),
            "warning": _hexToken("#d0a665"),
            "error": _hexToken("#ee9186"),
            "info": _hexToken("#91b1da"),
            "scrim": _hexToken("#000000", 0.55)
        };
    }

    function applyTokens(raw, animate) {
        var normalized = validatePalette(raw);
        if (!normalized)
            return false;
        _applyNormalized(normalized, animate === true);
        paletteSource = "session";
        if (raw && typeof raw === "object") {
            var m = {};
            if (raw.ambient_hue !== undefined) m.ambient_hue = raw.ambient_hue;
            if (raw.ambient_strength !== undefined) m.ambient_strength = raw.ambient_strength;
            if (raw.primary_contrast !== undefined) m.primary_contrast = raw.primary_contrast;
            if (raw.accent_contrast !== undefined) m.accent_contrast = raw.accent_contrast;
            if (raw.text_contrast !== undefined) m.text_contrast = raw.text_contrast;
            if (raw.secondary_text_contrast !== undefined)
                m.secondary_text_contrast = raw.secondary_text_contrast;
            if (raw.border_contrast !== undefined) m.border_contrast = raw.border_contrast;
            if (raw.sampled_pixels !== undefined) m.sampled_pixels = raw.sampled_pixels;
            if (raw.coverage !== undefined) m.coverage = raw.coverage;
            if (Array.isArray(raw.representatives))
                m.representatives = raw.representatives.length;
            metrics = m;
        } else {
            metrics = ({});
        }
        return true;
    }

    function reset(animate) {
        _applyNormalized(_fallbackTokens(), animate === true);
        paletteSource = "fallback";
        metrics = ({});
    }

    function _hex2(v) {
        var n = Math.max(0, Math.min(255, Math.round(v)));
        var s = n.toString(16);
        return s.length < 2 ? "0" + s : s;
    }

    function colorToHex(c) {
        return "#" + _hex2(c.r * 255) + _hex2(c.g * 255) + _hex2(c.b * 255);
    }

    function tokenHex(name) {
        var prop = _propertyFor(name);
        var c = theme[prop];
        return c ? colorToHex(c) : "#000000";
    }

    function tokenAlpha(name) {
        var a = _alphas ? _alphas[name] : undefined;
        return (typeof a === "number" && isFinite(a)) ? a : 1.0;
    }

    function tokensHex() {
        var out = {};
        for (var i = 0; i < tokenNames.length; i++)
            out[tokenNames[i]] = tokenHex(tokenNames[i]);
        return out;
    }

    function tokensAlpha() {
        var out = {};
        for (var i = 0; i < tokenNames.length; i++)
            out[tokenNames[i]] = tokenAlpha(tokenNames[i]);
        return out;
    }

    // --- animated transitions when a new palette is applied while visible ----
    Behavior on background { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on surface { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on surfaceVariant { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on surfaceElevated { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on surfaceHover { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on surfaceActive { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on primary { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on onPrimaryColor { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on secondary { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on tertiary { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on accent { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on onAccentColor { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on text { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on textSecondary { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on textMuted { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on border { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on borderStrong { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on focus { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on success { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on warning { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on error { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on info { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
    Behavior on scrim { ColorAnimation { duration: theme._duration; easing.type: Easing.InOutCubic } }
}
