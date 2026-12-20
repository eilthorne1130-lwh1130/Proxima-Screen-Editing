import QtQuick
import "theme"
import "js/geometry.js" as Geo

// Image stage: centered screenshot + two stroke canvases + crop selection and
// all pointer gestures. Coordinates: pointer events arrive in logical window
// pixels; image/crop/stroke state below is in image pixels.
Item {
    id: stage

    property string imageUrl: ""
    property int imageWidth: 0
    property int imageHeight: 0
    property real outputScale: 1
    property var crop: null
    property var strokes: []
    property var limits: null
    property string tool: "pen"
    property string strokeColor: "#ef4444"
    property int logicalWidth: 4
    property bool sessionActive: false
    property bool busy: false

    signal strokeCommitted(var stroke)
    signal cropCommitted(var rect)
    signal cropResetRequested()
    signal toastRequested(string message, string kind)
    signal imageLoaded()
    signal imageFailed()

    property var activeStroke: null
    property string dragMode: ""        // "", "pen", "new", "move", "resize"
    property string dragHandle: ""
    property var dragStartRect: null
    property real dragStartImgX: 0
    property real dragStartImgY: 0
    property real dragStartLogicalX: 0
    property real dragStartLogicalY: 0
    property bool dragMoved: false
    property var previewRect: null
    property int strokeMaxPoints: 1
    property bool strokeWarnedPoints: false
    property string hoverHandle: ""     // handle id under the pointer in crop mode

    readonly property var disp: Geo.computeDisplay(imageWidth, imageHeight, width, height, outputScale)
    readonly property bool draggingNewCrop: dragMode === "new"
    readonly property bool imageReady: imageUrl.length > 0 && shot.status === Image.Ready
    readonly property var effectiveCrop: previewRect ? previewRect : crop
    readonly property var selectionScreenRect: (disp && effectiveCrop
        && effectiveCrop.w > 0 && effectiveCrop.h > 0)
        ? Geo.imageRectToScreen(disp, effectiveCrop) : null
    // A fresh session starts with the full image as crop (= no selection yet).
    // The toolbar and selection chrome stay hidden until a region is framed or
    // the user is actively dragging one.
    readonly property bool hasSelection: !!crop && !!disp && (
        previewRect !== null
            ? (previewRect.w > 0 && previewRect.h > 0)
            : !Geo.isFullCrop(crop, imageWidth, imageHeight))
    readonly property bool framed: !!disp && (disp.w < width - 0.5 || disp.h < height - 0.5)
    readonly property var badgeRect: selection.badgeRect
    readonly property bool badgeAbove: selection.badgeLayout.valid
        && selection.badgeLayout.placement === "above"
    readonly property int totalPoints: {
        var n = 0;
        var list = strokes || [];
        for (var i = 0; i < list.length; i++) {
            if (list[i] && list[i].points)
                n += list[i].points.length;
        }
        return n;
    }

    function lim(name, fallback) {
        var l = limits;
        if (l && typeof l[name] === "number" && isFinite(l[name]))
            return l[name];
        return fallback;
    }

    function toast(msg, kind) {
        toastRequested(msg, kind || "info");
    }

    onSessionActiveChanged: if (!sessionActive) cancelPointer()
    onBusyChanged: if (busy) cancelPointer()
    onToolChanged: if (dragMode !== "") cancelPointer()
    onCropChanged: updateCursor(-1, -1)

    // --- letterbox framing (soft shadows + hairline outline) -----------------
    Rectangle {
        visible: stage.framed && stage.disp !== null
        x: stage.disp ? stage.disp.x - 20 : 0
        y: stage.disp ? stage.disp.y - 12 : 0
        width: stage.disp ? stage.disp.w + 40 : 0
        height: stage.disp ? stage.disp.h + 30 : 0
        radius: 26
        color: Theme.shadowSoft
    }
    Rectangle {
        visible: stage.framed && stage.disp !== null
        x: stage.disp ? stage.disp.x - 10 : 0
        y: stage.disp ? stage.disp.y - 6 : 0
        width: stage.disp ? stage.disp.w + 20 : 0
        height: stage.disp ? stage.disp.h + 16 : 0
        radius: 16
        color: Theme.imageShadowStrong
    }
    Rectangle {
        visible: stage.framed && stage.disp !== null
        x: stage.disp ? stage.disp.x - 1 : 0
        y: stage.disp ? stage.disp.y - 1 : 0
        width: stage.disp ? stage.disp.w + 2 : 0
        height: stage.disp ? stage.disp.h + 2 : 0
        color: "transparent"
        border.width: 1
        border.color: Theme.imageFrameStroke
        antialiasing: true
    }

    // --- image ---------------------------------------------------------------
    Image {
        id: shot
        x: stage.disp ? stage.disp.x : 0
        y: stage.disp ? stage.disp.y : 0
        width: stage.disp ? stage.disp.w : 0
        height: stage.disp ? stage.disp.h : 0
        visible: stage.imageUrl.length > 0 && stage.disp !== null
        source: stage.imageUrl
        cache: false
        smooth: true
        asynchronous: false
        fillMode: Image.Stretch
        onStatusChanged: {
            if (status === Image.Ready)
                stage.imageLoaded();
            else if (status === Image.Error)
                stage.imageFailed();
        }
    }

    // --- committed strokes ---------------------------------------------------
    StrokeLayer {
        id: committedLayer
        visible: stage.disp !== null && stage.imageWidth > 0
        x: stage.disp ? stage.disp.x : 0
        y: stage.disp ? stage.disp.y : 0
        width: stage.disp ? stage.disp.w : 0
        height: stage.disp ? stage.disp.h : 0
        imageWidth: stage.imageWidth
        imageHeight: stage.imageHeight
        crop: stage.crop
        strokes: stage.strokes
        activeStroke: null
        clipToCrop: true
    }

    // --- live stroke ---------------------------------------------------------
    StrokeLayer {
        id: liveLayer
        visible: stage.disp !== null && stage.imageWidth > 0
        x: stage.disp ? stage.disp.x : 0
        y: stage.disp ? stage.disp.y : 0
        width: stage.disp ? stage.disp.w : 0
        height: stage.disp ? stage.disp.h : 0
        imageWidth: stage.imageWidth
        imageHeight: stage.imageHeight
        crop: stage.crop
        strokes: []
        activeStroke: stage.activeStroke
        clipToCrop: true
        z: 1
    }

    // --- pointer input (above canvases, below selection chrome/badge) --------
    MouseArea {
        id: pointer
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        hoverEnabled: true
        preventStealing: true
        enabled: stage.sessionActive && !stage.busy
        cursorShape: Qt.CrossCursor

        onPressed: (mouse) => stage.pointerPressed(mouse.x, mouse.y)
        onPositionChanged: (mouse) => {
            if (pressed)
                stage.pointerMoved(mouse.x, mouse.y);
            else
                stage.updateCursor(mouse.x, mouse.y);
        }
        onReleased: (mouse) => stage.pointerReleased(mouse.x, mouse.y)
        onCanceled: stage.cancelPointer()
        onDoubleClicked: (mouse) => stage.pointerDoubleClicked(mouse.x, mouse.y)
        onEntered: stage.updateCursor(mouseX, mouseY)
        onExited: if (!pressed) stage.updateCursor(-1, -1)
    }

    // --- selection chrome + badge (only the badge reset button takes input) --
    SelectionLayer {
        id: selection
        anchors.fill: parent
        z: 10
        displayRect: stage.disp
        imageWidth: stage.imageWidth
        imageHeight: stage.imageHeight
        crop: stage.crop
        previewRect: stage.previewRect
        tool: stage.tool
        sessionActive: stage.sessionActive
        busy: stage.busy
        canReset: stage.sessionActive && !stage.busy && !!stage.crop
            && !Geo.isFullCrop(stage.crop, stage.imageWidth, stage.imageHeight)
        dragging: stage.dragMode !== ""
        hoverHandle: stage.hoverHandle
        activeHandle: stage.dragMode === "resize" ? stage.dragHandle : ""
        winWidth: stage.width
        winHeight: stage.height
        onResetRequested: {
            stage.cancelPointer();
            stage.cropResetRequested();
        }
    }

    // --- loading indicator ---------------------------------------------------
    Spinner {
        visible: stage.sessionActive && stage.imageUrl.length > 0 && !stage.imageReady
        z: 15
        width: 22
        height: 22
        size: 22
        color: Theme.textMuted
        running: visible
        x: stage.disp ? stage.disp.x + stage.disp.w / 2 - width / 2
            : (stage.width - width) / 2
        y: stage.disp ? stage.disp.y + stage.disp.h / 2 - height / 2
            : (stage.height - height) / 2
    }

    // ------------------------------------------------------------------------
    // pointer state machine
    // ------------------------------------------------------------------------
    function pointerPressed(px, py) {
        if (!sessionActive || busy || !disp || !crop || crop.w <= 0 || crop.h <= 0)
            return;
        if (tool === "pen")
            beginPen(px, py);
        else
            beginCrop(px, py);
        updateCursor(px, py);
    }

    function pointerMoved(px, py) {
        if (dragMode === "pen")
            movePen(px, py);
        else if (dragMode !== "")
            moveCrop(px, py);
        else
            updateCursor(px, py);
    }

    function pointerReleased(px, py) {
        if (dragMode === "pen")
            endPen();
        else if (dragMode !== "")
            endCrop();
        updateCursor(px, py);
    }

    function pointerDoubleClicked(px, py) {
        if (!sessionActive || busy || tool !== "crop" || !disp || !crop)
            return;
        var raw = Geo.screenToImage(disp, px, py);
        if (Geo.pointInRect(raw.x, raw.y, crop) && Geo.pointInDisplay(disp, px, py)) {
            cancelPointer();
            cropResetRequested();
        }
    }

    function cancelPointer() {
        if (activeStroke) {
            activeStroke = null;
            liveLayer.refresh();
        }
        dragMode = "";
        dragHandle = "";
        dragStartRect = null;
        dragMoved = false;
        previewRect = null;
        hoverHandle = "";
        updateCursor(-1, -1);
    }

    // --- pen gestures --------------------------------------------------------
    function pointNearCrop(ix, iy) {
        var eps = 0.01;
        return !!crop && ix >= crop.x - eps && ix <= crop.x + crop.w + eps
            && iy >= crop.y - eps && iy <= crop.y + crop.h + eps;
    }

    function beginPen(px, py) {
        if (!Geo.pointInDisplay(disp, px, py))
            return;
        var raw = Geo.screenToImage(disp, px, py);
        // Presses in the dimmed area outside a partial crop are ignored.
        if (!pointNearCrop(raw.x, raw.y))
            return;
        var maxStrokes = lim("max_strokes", 1000);
        if ((strokes ? strokes.length : 0) >= maxStrokes) {
            toast("已达到最大笔迹数量上限", "error");
            return;
        }
        var maxTotal = lim("max_total_points", 200000);
        var perStroke = lim("max_points_per_stroke", 50000);
        var remaining = maxTotal - totalPoints;
        if (remaining <= 0) {
            toast("总笔迹点数已达上限", "error");
            return;
        }
        var pt = Geo.clampPointToCrop(raw.x, raw.y, crop, imageWidth, imageHeight);
        var rawWidth = logicalWidth * disp.imagePerLogical;
        var maxW = lim("max_stroke_width", 4096);
        var widthOut = Geo.roundWidthWithin(rawWidth, maxW);
        if (rawWidth > maxW + 1e-6)
            toast("线宽已限制为 " + Geo.roundTo(maxW, 2) + " px", "info");
        activeStroke = {
            color: strokeColor,
            width: widthOut,
            points: [{ x: Geo.roundTo(pt.x, 3), y: Geo.roundTo(pt.y, 3) }]
        };
        dragMode = "pen";
        strokeMaxPoints = Math.max(1, Math.min(perStroke, remaining));
        strokeWarnedPoints = false;
        liveLayer.refresh();
    }

    function movePen(px, py) {
        var s = activeStroke;
        if (!s || !disp)
            return;
        var raw = Geo.screenToImage(disp, px, py);
        var pt = Geo.clampPointToCrop(raw.x, raw.y, crop, imageWidth, imageHeight);
        var last = s.points[s.points.length - 1];
        // Deduplicate points closer than 0.5 logical px (as displayed).
        if (Geo.distance(pt.x, pt.y, last.x, last.y) / disp.imagePerLogical < 0.5)
            return;
        if (s.points.length >= strokeMaxPoints) {
            if (!strokeWarnedPoints) {
                strokeWarnedPoints = true;
                var perStroke = lim("max_points_per_stroke", 50000);
                var remaining = lim("max_total_points", 200000) - totalPoints;
                toast(perStroke <= remaining ? "单笔笔迹点数已达上限" : "总笔迹点数已达上限", "info");
            }
            return;
        }
        s.points.push({ x: Geo.roundTo(pt.x, 3), y: Geo.roundTo(pt.y, 3) });
        liveLayer.refresh();
    }

    function endPen() {
        var s = activeStroke;
        activeStroke = null;
        dragMode = "";
        liveLayer.refresh();
        if (s && s.points && s.points.length > 0)
            strokeCommitted(s);
    }

    // --- crop gestures -------------------------------------------------------
    function beginCrop(px, py) {
        var inDisp = Geo.pointInDisplay(disp, px, py);
        var hit = Geo.cropHitTest(disp, crop, px, py, 7);
        if (!inDisp && hit === "new")
            return;
        var raw = Geo.screenToImage(disp, px, py);
        dragStartRect = { x: crop.x, y: crop.y, w: crop.w, h: crop.h };
        dragStartImgX = raw.x;
        dragStartImgY = raw.y;
        dragStartLogicalX = px;
        dragStartLogicalY = py;
        dragMoved = false;
        previewRect = null;
        if (hit === "move") {
            dragMode = "move";
            dragHandle = "";
        } else if (hit === "new") {
            dragMode = "new";
            dragHandle = "";
            dragStartImgX = Geo.clamp(raw.x, 0, imageWidth);
            dragStartImgY = Geo.clamp(raw.y, 0, imageHeight);
        } else {
            dragMode = "resize";
            dragHandle = hit;
        }
    }

    function moveCrop(px, py) {
        if (!disp)
            return;
        if (dragMode === "new") {
            if (!dragMoved) {
                if (Geo.distance(px, py, dragStartLogicalX, dragStartLogicalY) < 1.0)
                    return;
                dragMoved = true;
            }
            var raw = Geo.screenToImage(disp, px, py);
            var cx = Geo.clamp(raw.x, 0, imageWidth);
            var cy = Geo.clamp(raw.y, 0, imageHeight);
            previewRect = Geo.normalizeCropFromPoints(dragStartImgX, dragStartImgY, cx, cy,
                imageWidth, imageHeight);
        } else if (dragMode === "move") {
            var rawM = Geo.screenToImage(disp, px, py);
            previewRect = Geo.moveCrop(dragStartRect, rawM.x - dragStartImgX,
                rawM.y - dragStartImgY, imageWidth, imageHeight);
            dragMoved = true;
        } else if (dragMode === "resize") {
            var rawR = Geo.screenToImage(disp, px, py);
            previewRect = Geo.resizeCrop(dragStartRect, dragHandle,
                rawR.x - dragStartImgX, rawR.y - dragStartImgY, imageWidth, imageHeight);
            dragMoved = true;
        }
    }

    function endCrop() {
        var mode = dragMode;
        var rect = previewRect;
        var moved = dragMoved;
        dragMode = "";
        dragHandle = "";
        dragStartRect = null;
        dragMoved = false;
        previewRect = null;
        if (mode === "new") {
            if (moved && rect && rect.w >= 1 && rect.h >= 1 && !Geo.cropEqual(rect, crop))
                cropCommitted(rect);
        } else if (rect && !Geo.cropEqual(rect, crop)) {
            cropCommitted(rect);
        }
    }

    // --- cursors -------------------------------------------------------------
    function cursorForDrag() {
        if (dragMode === "pen" || dragMode === "new")
            return Qt.CrossCursor;
        if (dragMode === "move")
            return Qt.SizeAllCursor;
        var h = dragHandle;
        if (h === "nw" || h === "se")
            return Qt.SizeFDiagCursor;
        if (h === "ne" || h === "sw")
            return Qt.SizeBDiagCursor;
        if (h === "n" || h === "s")
            return Qt.SizeVerCursor;
        if (h === "e" || h === "w")
            return Qt.SizeHorCursor;
        return Qt.ArrowCursor;
    }

    function updateCursor(px, py) {
        if (!sessionActive || busy) {
            hoverHandle = "";
            pointer.cursorShape = Qt.ArrowCursor;
            return;
        }
        if (tool === "pen") {
            hoverHandle = "";
            pointer.cursorShape = Qt.CrossCursor;
            return;
        }
        if (!disp) {
            hoverHandle = "";
            pointer.cursorShape = Qt.ArrowCursor;
            return;
        }
        if (dragMode !== "") {
            hoverHandle = "";
            pointer.cursorShape = cursorForDrag();
            return;
        }
        if (!Geo.pointInDisplay(disp, px, py)) {
            hoverHandle = "";
            pointer.cursorShape = Qt.ArrowCursor;
            return;
        }
        var hit = Geo.cropHitTest(disp, crop, px, py, 7);
        if (hit === "nw" || hit === "n" || hit === "ne" || hit === "e"
                || hit === "se" || hit === "s" || hit === "sw" || hit === "w")
            hoverHandle = hit;
        else
            hoverHandle = "";
        if (hit === "move")
            pointer.cursorShape = Qt.SizeAllCursor;
        else if (hit === "new")
            pointer.cursorShape = Qt.CrossCursor;
        else if (hit === "nw" || hit === "se")
            pointer.cursorShape = Qt.SizeFDiagCursor;
        else if (hit === "ne" || hit === "sw")
            pointer.cursorShape = Qt.SizeBDiagCursor;
        else if (hit === "n" || hit === "s")
            pointer.cursorShape = Qt.SizeVerCursor;
        else if (hit === "e" || hit === "w")
            pointer.cursorShape = Qt.SizeHorCursor;
        else
            pointer.cursorShape = Qt.ArrowCursor;
    }
}
