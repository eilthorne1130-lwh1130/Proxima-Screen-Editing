.pragma library
// Geometry helpers shared by the Proxima-Screen-editing overlay.
// Pure JavaScript: all rectangles are plain {x, y, w, h} objects so the same
// math applies to logical screen coordinates and image pixel coordinates.

function isFiniteNumber(v) {
    return typeof v === "number" && isFinite(v);
}

function clamp(v, lo, hi) {
    if (!isFiniteNumber(v))
        return lo;
    if (v < lo)
        return lo;
    if (v > hi)
        return hi;
    return v;
}

// Resolve the output scale from the live window's devicePixelRatio first
// (Quickshell 0.3.2 exposes no ShellScreen.scale and its screen-level
// devicePixelRatio does not track fractional Niri scales), falling back to a
// screen-level scale if provided.
function resolveScale(winDpr, screenScale) {
    if (isFiniteNumber(winDpr) && winDpr > 0)
        return winDpr;
    if (isFiniteNumber(screenScale) && screenScale > 0)
        return screenScale;
    return 1;
}

// Mirror of proxima_core::geometry::compute_display:
//   native = image_px / scale
//   fit = min(1, winW / nativeW, winH / nativeH)
//   display = native * fit, centered in the logical window.
// Returns null when inputs are invalid.
function computeDisplay(imgW, imgH, winW, winH, scale) {
    if (!isFiniteNumber(imgW) || !isFiniteNumber(imgH) || imgW <= 0 || imgH <= 0)
        return null;
    if (!isFiniteNumber(winW) || !isFiniteNumber(winH) || winW <= 0 || winH <= 0)
        return null;
    if (!isFiniteNumber(scale) || scale <= 0)
        return null;
    var nativeW = imgW / scale;
    var nativeH = imgH / scale;
    var fit = Math.min(1, winW / nativeW, winH / nativeH);
    var w = nativeW * fit;
    var h = nativeH * fit;
    if (!isFiniteNumber(w) || !isFiniteNumber(h) || w <= 0 || h <= 0)
        return null;
    return {
        x: (winW - w) / 2,
        y: (winH - h) / 2,
        w: w,
        h: h,
        scale: scale,
        imagePerLogical: imgW / w,
        imageWidth: imgW,
        imageHeight: imgH
    };
}

function screenToImage(disp, px, py) {
    if (!disp)
        return { x: 0, y: 0 };
    return {
        x: (px - disp.x) * disp.imagePerLogical,
        y: (py - disp.y) * disp.imagePerLogical
    };
}

function imageToScreen(disp, ix, iy) {
    if (!disp)
        return { x: 0, y: 0 };
    return {
        x: disp.x + ix / disp.imagePerLogical,
        y: disp.y + iy / disp.imagePerLogical
    };
}

function pointInDisplay(disp, px, py) {
    if (!disp || !isFiniteNumber(px) || !isFiniteNumber(py))
        return false;
    return px >= disp.x && px <= disp.x + disp.w
        && py >= disp.y && py <= disp.y + disp.h;
}

function imageRectToScreen(disp, rect) {
    if (!disp || !rect)
        return { x: 0, y: 0, w: 0, h: 0 };
    var s = 1 / disp.imagePerLogical;
    return {
        x: disp.x + rect.x * s,
        y: disp.y + rect.y * s,
        w: rect.w * s,
        h: rect.h * s
    };
}

function distance(ax, ay, bx, by) {
    var dx = ax - bx;
    var dy = ay - by;
    return Math.sqrt(dx * dx + dy * dy);
}

function clampPointToCrop(ix, iy, crop, imgW, imgH) {
    var x0 = clamp(crop.x, 0, imgW);
    var y0 = clamp(crop.y, 0, imgH);
    var x1 = clamp(crop.x + crop.w, x0, imgW);
    var y1 = clamp(crop.y + crop.h, y0, imgH);
    return {
        x: clamp(ix, x0, x1),
        y: clamp(iy, y0, y1)
    };
}

function pointInRect(px, py, rect) {
    return px >= rect.x && px <= rect.x + rect.w
        && py >= rect.y && py <= rect.y + rect.h;
}

// Convert two image-pixel endpoints (any order, possibly fractional or out of
// bounds) into an integer crop rectangle with w,h >= 1 clamped to the image.
function normalizeCropFromPoints(ax, ay, bx, by, imgW, imgH) {
    var W = imgW | 0;
    var H = imgH | 0;
    if (W < 1 || H < 1)
        return { x: 0, y: 0, w: 0, h: 0 };
    if (!isFiniteNumber(ax)) ax = 0;
    if (!isFiniteNumber(ay)) ay = 0;
    if (!isFiniteNumber(bx)) bx = ax;
    if (!isFiniteNumber(by)) by = ay;
    var lx = Math.min(ax, bx);
    var rx = Math.max(ax, bx);
    var ty = Math.min(ay, by);
    var by2 = Math.max(ay, by);
    var x0 = clamp(Math.round(lx), 0, W);
    var x1 = clamp(Math.round(rx), 0, W);
    var y0 = clamp(Math.round(ty), 0, H);
    var y1 = clamp(Math.round(by2), 0, H);
    if (x1 <= x0) {
        if (x0 >= W) {
            x0 = W - 1;
            x1 = W;
        } else {
            x1 = x0 + 1;
        }
    }
    if (y1 <= y0) {
        if (y0 >= H) {
            y0 = H - 1;
            y1 = H;
        } else {
            y1 = y0 + 1;
        }
    }
    return { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
}

// Sanitize an arbitrary {x,y,w,h} crop rectangle (negative w/h allowed, as
// produced by reversed drags) into a valid integer rect inside the image.
function sanitizeCrop(rect, imgW, imgH) {
    if (!rect)
        return { x: 0, y: 0, w: 1, h: 1 };
    var rx = isFiniteNumber(rect.x) ? rect.x : 0;
    var ry = isFiniteNumber(rect.y) ? rect.y : 0;
    var rw = isFiniteNumber(rect.w) ? rect.w : 0;
    var rh = isFiniteNumber(rect.h) ? rect.h : 0;
    return normalizeCropFromPoints(rx, ry, rx + rw, ry + rh, imgW, imgH);
}

function moveCrop(rect, dx, dy, imgW, imgH) {
    var W = imgW | 0;
    var H = imgH | 0;
    var w = clamp(Math.round(rect.w), 1, W);
    var h = clamp(Math.round(rect.h), 1, H);
    var x = clamp(Math.round(rect.x + (isFiniteNumber(dx) ? dx : 0)), 0, W - w);
    var y = clamp(Math.round(rect.y + (isFiniteNumber(dy) ? dy : 0)), 0, H - h);
    return { x: x, y: y, w: w, h: h };
}

// Resize a crop rectangle by dragging one of eight handles: n, s, e, w, ne,
// nw, se, sw. `dx`/`dy` are image-pixel deltas from the drag origin.
function resizeCrop(rect, handle, dx, dy, imgW, imgH) {
    var W = imgW | 0;
    var H = imgH | 0;
    var x0 = clamp(Math.round(rect.x), 0, W - 1);
    var y0 = clamp(Math.round(rect.y), 0, H - 1);
    var x1 = clamp(Math.round(rect.x + rect.w), x0 + 1, W);
    var y1 = clamp(Math.round(rect.y + rect.h), y0 + 1, H);
    var h = String(handle || "");
    var ddx = isFiniteNumber(dx) ? dx : 0;
    var ddy = isFiniteNumber(dy) ? dy : 0;
    if (h.indexOf("w") >= 0)
        x0 = clamp(Math.round(x0 + ddx), 0, x1 - 1);
    if (h.indexOf("e") >= 0)
        x1 = clamp(Math.round(x1 + ddx), x0 + 1, W);
    if (h.indexOf("n") >= 0)
        y0 = clamp(Math.round(y0 + ddy), 0, y1 - 1);
    if (h.indexOf("s") >= 0)
        y1 = clamp(Math.round(y1 + ddy), y0 + 1, H);
    return { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
}

// Handle centers in logical window coordinates for the current selection rect.
function handleCenters(sel) {
    var mx = sel.x + sel.w / 2;
    var my = sel.y + sel.h / 2;
    var rx = sel.x + sel.w;
    var by = sel.y + sel.h;
    return [
        { id: "nw", x: sel.x, y: sel.y },
        { id: "ne", x: rx, y: sel.y },
        { id: "se", x: rx, y: by },
        { id: "sw", x: sel.x, y: by },
        { id: "n", x: mx, y: sel.y },
        { id: "e", x: rx, y: my },
        { id: "s", x: mx, y: by },
        { id: "w", x: sel.x, y: my }
    ];
}

// Hit test a pointer position (logical) against the current crop selection.
// Returns a handle id ("nw","n","ne","e","se","s","sw","w"), "move", or "new".
// When the crop covers the full image, dragging inside (away from handles)
// starts a new selection because a full-image crop cannot be moved.
function cropHitTest(disp, crop, px, py, tolerance) {
    if (!disp || !crop)
        return "new";
    if (!isFiniteNumber(px) || !isFiniteNumber(py))
        return "new";
    var tol = isFiniteNumber(tolerance) ? tolerance : 7;
    var sel = imageRectToScreen(disp, crop);
    var handles = handleCenters(sel);
    for (var i = 0; i < handles.length; i++) {
        var h = handles[i];
        if (Math.abs(px - h.x) <= tol && Math.abs(py - h.y) <= tol)
            return h.id;
    }
    if (px >= sel.x && px <= sel.x + sel.w && py >= sel.y && py <= sel.y + sel.h) {
        if (isFullCrop(crop, disp.imageWidth, disp.imageHeight))
            return "new";
        return "move";
    }
    return "new";
}

function isFullCrop(crop, imgW, imgH) {
    return !!crop && crop.x === 0 && crop.y === 0
        && crop.w === imgW && crop.h === imgH;
}

function cropEqual(a, b) {
    return !!a && !!b && a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h;
}

function roundTo(v, digits) {
    var p = Math.pow(10, digits);
    return Math.round(v * p) / p;
}

// Clamp a stroke width to the backend limit and round to 3 decimals without
// ever rounding up past that limit.
function roundWidthWithin(widthPx, maxWidth) {
    var w = clampStrokeWidth(widthPx, maxWidth);
    var r = Math.round(w * 1000) / 1000;
    if (isFiniteNumber(maxWidth) && maxWidth > 0 && r > maxWidth)
        r = Math.floor(maxWidth * 1000) / 1000;
    if (!(r > 0))
        r = w;
    return r;
}

// Clamp a logical stroke width (converted to image px) to the limit.
function clampStrokeWidth(widthPx, maxWidth) {
    var w = isFiniteNumber(widthPx) && widthPx > 0 ? widthPx : 1;
    if (isFiniteNumber(maxWidth) && maxWidth > 0 && w > maxWidth)
        w = maxWidth;
    return w;
}

function isValidColor(hex) {
    return typeof hex === "string" && /^#[0-9a-fA-F]{6}$/.test(hex);
}

// --- Selection-attached chrome anchoring -------------------------------------
// The editing toolbar and size badge follow the selection rectangle. Pure
// functions so the same rules can be unit-tested outside QML.

var ANCHOR_GAP = 8;        // gap between selection edge and toolbar
var ANCHOR_EDGE = 12;      // minimum distance from window edges
var ANCHOR_INSET = 10;     // inset when the toolbar sits inside the selection
var ANCHOR_TICK_W = 32;    // anchor tick width
var BADGE_GAP = 8;
var BADGE_INSET = 8;

function numOr(value, fallback) {
    return isFiniteNumber(value) ? value : fallback;
}

// Compute the toolbar position for the current selection (logical window
// coordinates). Preference: directly below the selection, then flipped above,
// then inside the selection bottom for tall/full selections. Horizontally the
// toolbar is centered on the selection and clamped to the window margin.
function anchorToolbar(sel, tbW, tbH, winW, winH, opts) {
    var o = opts || {};
    var gap = numOr(o.gap, ANCHOR_GAP);
    var edge = numOr(o.edge, ANCHOR_EDGE);
    var inset = numOr(o.inset, ANCHOR_INSET);
    var bad = {
        valid: false, placement: "hidden", x: 0, y: 0,
        w: numOr(tbW, 0), h: numOr(tbH, 0),
        tickX: 0, tickVisible: false, tickEdge: "top",
        clampedX: false, gap: gap
    };
    if (!sel || !(tbW > 0) || !(tbH > 0) || !(winW > 0) || !(winH > 0))
        return bad;
    var l = clamp(sel.x, 0, winW);
    var t = clamp(sel.y, 0, winH);
    var r = clamp(sel.x + sel.w, 0, winW);
    var b = clamp(sel.y + sel.h, 0, winH);
    if (!(r > l && b > t))
        return bad;

    var placement, y;
    if (b + gap + tbH <= winH - edge) {
        placement = "below";
        y = b + gap;
    } else if (t - gap - tbH >= edge) {
        placement = "above";
        y = t - gap - tbH;
    } else {
        placement = "inside";
        y = clamp(b - inset - tbH, edge, Math.max(edge, winH - edge - tbH));
    }

    var centerX = (l + r) / 2;
    var maxX = winW - edge - tbW;
    var rawX = centerX - tbW / 2;
    var x;
    if (maxX < edge)
        x = (winW - tbW) / 2;
    else
        x = clamp(rawX, edge, maxX);
    x = Math.round(x);
    y = Math.round(y);
    var clampedX = Math.abs(x - rawX) > 0.5 || maxX < edge;

    var tickVisible = placement !== "inside";
    var tc = clamp(centerX - x, ANCHOR_TICK_W / 2,
        Math.max(ANCHOR_TICK_W / 2, tbW - ANCHOR_TICK_W / 2));
    return {
        valid: true,
        placement: placement,
        x: x,
        y: y,
        w: tbW,
        h: tbH,
        tickX: Math.round(tc - ANCHOR_TICK_W / 2),
        tickVisible: tickVisible,
        tickEdge: placement === "above" ? "bottom" : "top",
        clampedX: clampedX,
        gap: placement === "inside" ? 0 : gap
    };
}

// Compute the size badge position: above-left of the selection when there is
// room, otherwise inside its top-left corner.
function anchorBadge(sel, badgeW, badgeH, winW, winH, opts) {
    var o = opts || {};
    var gap = numOr(o.gap, BADGE_GAP);
    var edge = numOr(o.edge, ANCHOR_EDGE);
    var inset = numOr(o.inset, BADGE_INSET);
    var bad = { valid: false, placement: "hidden", x: 0, y: 0, w: numOr(badgeW, 0), h: numOr(badgeH, 0) };
    if (!sel || !(badgeW > 0) || !(badgeH > 0) || !(winW > 0) || !(winH > 0))
        return bad;
    var l = clamp(sel.x, 0, winW);
    var t = clamp(sel.y, 0, winH);
    var r = clamp(sel.x + sel.w, 0, winW);
    var b = clamp(sel.y + sel.h, 0, winH);
    if (!(r > l && b > t))
        return bad;
    var maxX = winW - edge - badgeW;
    var x, y, placement;
    if (t - gap - badgeH >= edge) {
        placement = "above";
        x = maxX < edge ? edge : clamp(l, edge, maxX);
        y = t - gap - badgeH;
    } else {
        placement = "inside";
        x = maxX < edge ? edge : clamp(l + inset, edge, maxX);
        y = clamp(t + inset, edge, Math.max(edge, winH - edge - badgeH));
    }
    return {
        valid: true, placement: placement,
        x: Math.round(x), y: Math.round(y), w: badgeW, h: badgeH
    };
}
