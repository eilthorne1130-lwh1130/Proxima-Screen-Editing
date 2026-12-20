import QtQuick
import Quickshell
import Quickshell.Wayland
import "theme"
import "js/geometry.js" as Geo

// Fullscreen layer-shell overlay. Hidden (no layer surface) between sessions;
// shown on the output named by the session and kept alive by the daemon.
PanelWindow {
    id: overlay

    // --- window / layer-shell setup -----------------------------------------
    visible: false
    color: "transparent"
    property var targetScreen: null
    screen: overlay.targetScreen

    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.namespace: "proxima-screen-editing"
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.Exclusive
    WlrLayershell.exclusionMode: ExclusionMode.Ignore
    anchors {
        top: true
        left: true
        right: true
        bottom: true
    }

    // --- document state (image-pixel units) ----------------------------------
    property bool sessionActive: false
    property var session: null
    property int imageWidth: 0
    property int imageHeight: 0
    property string imageUrl: ""
    property var crop: ({ x: 0, y: 0, w: 0, h: 0 })
    property var strokes: []
    property var undoStack: []
    property var redoStack: []
    property bool canUndo: false
    property bool canRedo: false
    property string tool: "pen"
    property string strokeColor: "#ef4444"
    property int logicalWidth: 4
    property bool toolbarVisible: true
    property string pendingExport: ""      // "copy" | "save" while in flight

    // --- transient state -----------------------------------------------------
    property bool exporting: false        // copy/save request or closed transition
    property string closing: ""           // "", "cancel", "copy", "save", "closed"
    property var exportAck: null          // { type, result } from copy/save ack
    property int pendingCropAcks: 0
    property int pendingSyncs: 0
    property bool shownSent: false
    property real showStartMs: 0
    property bool disconnectedDuringSession: false
    property real appearOpacity: 0

    property bool toastVisible: false
    property string toastText: ""
    property string toastKind: "info"
    property var lastToast: ({ text: "", kind: "", at: 0 })
    property string lastError: ""

    readonly property var swatchColors: ["#ef4444", "#f59e0b", "#22c55e", "#3b82f6", "#ffffff", "#111827"]
    readonly property bool busy: exporting || closing !== "" || pendingSyncs > 0
    readonly property bool linkReady: backend.connected && backend.authenticated
    readonly property bool interactive: sessionActive && !busy && linkReady
    readonly property real outputScale: Geo.resolveScale(overlay.devicePixelRatio,
        (overlay.targetScreen && typeof overlay.targetScreen.scale === "number")
            ? overlay.targetScreen.scale : undefined)

    Component.onCompleted: {
        if (!overlay.targetScreen && Quickshell.screens.length > 0)
            overlay.targetScreen = Quickshell.screens[0];
    }

    onBackingWindowVisibleChanged: {
        if (backingWindowVisible) {
            overlay.regrabFocus();
            overlay.maybeSendShown();
        }
    }

    // --- protocol ------------------------------------------------------------
    Backend {
        id: backend
        onHelloOk: overlay.handleHelloOk()
        onSessionReceived: (s) => overlay.showSession(s)
        onAckReceived: (ack) => overlay.handleAck(ack)
        onClosedReceived: (msg) => overlay.handleClosed(msg)
        onDisconnected: overlay.handleDisconnected()
    }

    // Inhibit compositor shortcuts while the modal editor is visible (optional;
    // if the compositor lacks the protocol the inhibitor simply stays inactive).
    ShortcutInhibitor {
        id: inhibitor
        window: overlay
        enabled: overlay.sessionActive && overlay.visible
    }

    Timer {
        id: toastTimer
        interval: 2500
        onTriggered: overlay.toastVisible = false
    }
    Timer {
        id: successTimer
        interval: 600
        onTriggered: overlay.hideAndClear()
    }

    // --- visual tree ---------------------------------------------------------
    Item {
        id: content
        anchors.fill: parent
        opacity: overlay.appearOpacity
        visible: overlay.sessionActive || opacity > 0

        // Opaque Monet-tinted backdrop; the layer surface itself is transparent
        // so the appear fade can blend from the live desktop.
        Rectangle {
            anchors.fill: parent
            z: -1
            gradient: Gradient {
                GradientStop { position: 0.0; color: Theme.backdropTop }
                GradientStop { position: 0.45; color: Theme.background }
                GradientStop { position: 1.0; color: Theme.backdropBottom }
            }
        }

        ImageStage {
            id: stage
            anchors.fill: parent
            imageUrl: overlay.imageUrl
            imageWidth: overlay.imageWidth
            imageHeight: overlay.imageHeight
            outputScale: overlay.outputScale
            crop: overlay.crop
            strokes: overlay.strokes
            limits: overlay.session ? overlay.session.limits : null
            tool: overlay.tool
            strokeColor: overlay.strokeColor
            logicalWidth: overlay.logicalWidth
            sessionActive: overlay.sessionActive
            busy: overlay.busy || !overlay.linkReady
            onStrokeCommitted: (stroke) => overlay.commitStroke(stroke)
            onCropCommitted: (rect) => overlay.commitCrop(rect)
            onCropResetRequested: overlay.resetCrop()
            onToastRequested: (message, kind) => overlay.showToast(message, kind)
            onImageLoaded: overlay.maybeSendShown()
            onImageFailed: overlay.handleImageFailed()
        }

        Toolbar {
            id: toolbar
            z: 20
            shown: overlay.sessionActive && overlay.toolbarVisible
                && !stage.draggingNewCrop && stage.hasSelection
            interactive: overlay.interactive
            busyAction: overlay.closing === "cancel" ? "cancel"
                : (overlay.exporting ? overlay.pendingExport : "")
            tool: overlay.tool
            strokeColor: overlay.strokeColor
            logicalWidth: overlay.logicalWidth
            canUndo: overlay.canUndo
            canRedo: overlay.canRedo
            anchorRect: stage.selectionScreenRect
            windowWidth: content.width
            windowHeight: content.height
            onCropClicked: overlay.setToolMode("crop")
            onPenClicked: overlay.setToolMode("pen")
            onColorSelected: (hex) => overlay.setColor(hex)
            onWidthSelected: (w) => overlay.setStrokeLogicalWidth(w)
            onUndoClicked: overlay.requestUndo()
            onRedoClicked: overlay.requestRedo()
            onCopyClicked: overlay.requestCopy()
            onSaveClicked: overlay.requestSave()
            onCloseClicked: overlay.requestCancel()
        }

        Toast {
            id: toast
            z: 30
            shown: overlay.toastVisible
            text: overlay.toastText
            kind: overlay.toastKind
            windowWidth: content.width
        }

        Item {
            id: keyScope
            anchors.fill: parent
            focus: true
            Keys.onPressed: (event) => overlay.handleKey(event)
            onActiveFocusChanged: {
                if (!activeFocus && overlay.visible && overlay.sessionActive)
                    Qt.callLater(overlay.regrabFocus);
            }
        }

        // Test harness driver: only loaded when PROXIMA_TEST_HARNESS=1 and the
        // build embedded test_driver.qml (production builds omit the file).
        Loader {
            id: testDriverLoader
            active: Quickshell.env("PROXIMA_TEST_HARNESS") === "1"
            source: active ? "test_driver.qml" : ""
            onLoaded: {
                if (item && item.attach)
                    item.attach(overlay);
            }
        }
    }

    Behavior on appearOpacity {
        NumberAnimation { duration: 120; easing.type: Easing.OutCubic }
    }

    // ------------------------------------------------------------------------
    // session lifecycle
    // ------------------------------------------------------------------------
    function chooseScreen(outputName) {
        var screens = Quickshell.screens;
        if (!screens || screens.length === 0)
            return null;
        if (outputName) {
            for (var i = 0; i < screens.length; i++) {
                if (screens[i] && screens[i].name === outputName)
                    return screens[i];
            }
        }
        return screens[0];
    }

    function showSession(s) {
        if (!s || typeof s !== "object")
            return;
        var w = Number(s.image_width);
        var h = Number(s.image_height);
        if (!isFinite(w) || !isFinite(h) || w < 1 || h < 1) {
            console.warn("proxima-ui: ignoring session with invalid image dimensions");
            return;
        }
        w = Math.floor(w);
        h = Math.floor(h);
        successTimer.stop();
        toastTimer.stop();
        toastVisible = false;
        stage.cancelPointer();
        exporting = false;
        closing = "";
        exportAck = null;
        pendingExport = "";
        pendingCropAcks = 0;
        pendingSyncs = 0;
        disconnectedDuringSession = false;
        showStartMs = Date.now();
        shownSent = false;
        imageWidth = w;
        imageHeight = h;
        imageUrl = typeof s.image_url === "string" ? s.image_url : "";
        session = {
            session_id: s.session_id,
            image_url: imageUrl,
            image_width: w,
            image_height: h,
            output_name: (typeof s.output_name === "string" && s.output_name.length > 0)
                ? s.output_name : null,
            source_kind: typeof s.source_kind === "string" ? s.source_kind : "",
            source_label: typeof s.source_label === "string" ? s.source_label : "",
            limits: s.limits || null
        };
        var full = { x: 0, y: 0, w: w, h: h };
        crop = (s.crop && typeof s.crop === "object")
            ? Geo.sanitizeCrop(s.crop, w, h) : full;
        if (crop.w < 1 || crop.h < 1)
            crop = full;
        strokes = [];
        undoStack = [];
        redoStack = [];
        canUndo = false;
        canRedo = false;
        // Open in crop mode so the selection rectangle (and its attached
        // toolbar) is immediately ready for framing a region.
        tool = "crop";
        strokeColor = "#ef4444";
        logicalWidth = 4;
        toolbarVisible = true;
        lastError = "";
        var scr = chooseScreen(session.output_name);
        if (scr)
            targetScreen = scr;
        // Native Monet palette from the session image; reject invalid/absent
        // palettes atomically and fall back to the built-in neutral theme.
        var wasVisible = overlay.visible && overlay.sessionActive;
        if (!Theme.applyTokens(s.theme, wasVisible))
            Theme.reset(wasVisible);
        sessionActive = true;
        appearOpacity = 0;
        overlay.visible = true;
        Qt.callLater(overlay.afterShow);
    }

    function afterShow() {
        regrabFocus();
        appearOpacity = 1;
        maybeSendShown();
    }

    function regrabFocus() {
        if (overlay.visible && overlay.sessionActive && keyScope && !keyScope.activeFocus)
            keyScope.forceActiveFocus();
    }

    function maybeSendShown() {
        if (!sessionActive || shownSent)
            return;
        if (!stage.imageReady)
            return;
        if (!overlay.visible || !overlay.backingWindowVisible)
            return;
        shownSent = true;
        backend.sendShown(Math.max(0, Date.now() - showStartMs));
    }

    function hideAndClear() {
        toastTimer.stop();
        successTimer.stop();
        stage.cancelPointer();
        toastVisible = false;
        overlay.visible = false;
        sessionActive = false;
        imageUrl = "";
        imageWidth = 0;
        imageHeight = 0;
        crop = { x: 0, y: 0, w: 0, h: 0 };
        strokes = [];
        undoStack = [];
        redoStack = [];
        canUndo = false;
        canRedo = false;
        session = null;
        exporting = false;
        closing = "";
        exportAck = null;
        pendingCropAcks = 0;
        pendingSyncs = 0;
        tool = "pen";
        toolbarVisible = true;
        shownSent = false;
        appearOpacity = 0;
        lastError = "";
        pendingExport = "";
        Theme.reset(false);
    }

    // ------------------------------------------------------------------------
    // daemon events
    // ------------------------------------------------------------------------
    function handleHelloOk() {
        if (!sessionActive)
            return;
        if (!shownSent && stage.imageReady)
            maybeSendShown();
        if (disconnectedDuringSession) {
            disconnectedDuringSession = false;
            requestSync();
            showToast("已重新连接", "info");
        } else {
            requestSync();
        }
    }

    function handleDisconnected() {
        if (!sessionActive)
            return;
        disconnectedDuringSession = true;
        pendingSyncs = 0;
        if (exporting || closing === "cancel") {
            exporting = false;
            closing = "";
            exportAck = null;
            pendingExport = "";
        }
        showToast("与守护进程的连接已断开，正在重连", "error");
    }

    function handleImageFailed() {
        console.warn("proxima-ui: failed to load session image");
        showToast("无法加载图像预览", "error");
    }

    function handleClosed(msg) {
        if (!msg || !sessionActive)
            return;
        var reason = msg.reason || "";
        if (reason === "cancelled" || reason === "shutdown") {
            hideAndClear();
            return;
        }
        if (reason === "saved" || reason === "copied") {
            if (closing === "closed")
                return;
            closing = "closed";
            exporting = false;
            pendingExport = "";
            stage.cancelPointer();
            var text = "";
            if (reason === "saved") {
                if (msg.path && msg.path.length > 0)
                    text = "已保存：" + msg.path;
                else if (msg.message && msg.message.length > 0)
                    text = msg.message;
                else
                    text = "已保存";
            } else {
                if (msg.message && msg.message.length > 0)
                    text = msg.message;
                else if (exportAck && exportAck.type === "copy" && exportAck.result
                         && exportAck.result.message && exportAck.result.message.length > 0)
                    text = exportAck.result.message;
                else
                    text = "已复制到剪贴板";
            }
            showToast(text, "success");
            successTimer.restart();
            return;
        }
        hideAndClear();
    }

    function handleAck(ack) {
        if (!ack || !sessionActive)
            return;
        var type = ack.type;
        var res = ack.result || null;
        if (type === "sync") {
            if (pendingSyncs > 0)
                pendingSyncs -= 1;
            if (ack.ok) {
                adoptSync(res);
            } else if (ack.error && (ack.error.code === "no_session" || ack.error.code === "auth_failed")) {
                // The daemon no longer owns this session (e.g. it treated a
                // reconnecting UI as a new client and cancelled it): hide
                // instead of leaving a dead overlay on screen.
                hideAndClear();
            } else {
                showError(ack, "同步状态失败");
            }
            return;
        }
        if (type === "copy" || type === "save") {
            if (ack.ok) {
                exportAck = { type: type, result: res };
                if (closing !== "closed")
                    closing = type;
            } else {
                if (closing === "closed")
                    return;
                exporting = false;
                closing = "";
                exportAck = null;
                pendingExport = "";
                showError(ack, type === "copy" ? "复制失败" : "保存失败");
            }
            return;
        }
        if (type === "cancel") {
            if (!ack.ok && closing !== "closed") {
                closing = "";
                pendingExport = "";
                showError(ack, "取消失败");
            }
            return;
        }
        if (closing === "closed")
            return;
        if (type === "stroke") {
            handleStrokeAck(ack);
        } else if (type === "set_crop") {
            handleCropAck(ack);
        } else if (type === "undo" || type === "redo") {
            handleHistoryAck(ack, type);
        }
    }

    function showError(ack, fallback) {
        var msg = (ack && ack.error && typeof ack.error.message === "string"
                   && ack.error.message.length > 0) ? ack.error.message : fallback;
        lastError = msg;
        showToast(msg, "error");
    }

    function handleStrokeAck(ack) {
        var res = ack.result;
        if (!ack.ok) {
            showError(ack, "笔迹提交失败");
            requestSync();
            return;
        }
        if (!res) {
            requestSync();
            return;
        }
        if (typeof res.can_undo === "boolean")
            canUndo = res.can_undo;
        if (typeof res.can_redo === "boolean")
            canRedo = res.can_redo;
        if (typeof res.strokes === "number" && res.strokes > strokes.length) {
            requestSync();
            return;
        }
        if (res.crop && typeof res.crop === "object" && pendingCropAcks === 0) {
            var rc = Geo.sanitizeCrop(res.crop, imageWidth, imageHeight);
            if (!Geo.cropEqual(rc, crop))
                requestSync();
        }
    }

    function handleCropAck(ack) {
        if (pendingCropAcks > 0)
            pendingCropAcks -= 1;
        var res = ack.result;
        if (!ack.ok) {
            pendingCropAcks = 0;
            showError(ack, "裁剪失败");
            requestSync();
            return;
        }
        if (!res) {
            requestSync();
            return;
        }
        if (typeof res.can_undo === "boolean")
            canUndo = res.can_undo;
        if (typeof res.can_redo === "boolean")
            canRedo = res.can_redo;
        if (pendingCropAcks === 0 && res.crop && typeof res.crop === "object") {
            var rc = Geo.sanitizeCrop(res.crop, imageWidth, imageHeight);
            if (undoStack.length > 0) {
                var last = undoStack[undoStack.length - 1];
                if (last.kind === "crop" && ack.meta && ack.meta.rect
                        && Geo.cropEqual(last.reqTo, ack.meta.rect))
                    last.to = { x: rc.x, y: rc.y, w: rc.w, h: rc.h };
            }
            if (!Geo.cropEqual(rc, crop))
                crop = rc;
        }
        if (typeof res.strokes === "number" && res.strokes > strokes.length)
            requestSync();
    }

    function handleHistoryAck(ack, type) {
        var res = ack.result;
        if (!ack.ok) {
            showError(ack, type === "undo" ? "撤销失败" : "重做失败");
            requestSync();
            return;
        }
        var needSync = false;
        if (type === "undo") {
            if (undoStack.length > 0) {
                var op = undoStack[undoStack.length - 1];
                undoStack = undoStack.slice(0, undoStack.length - 1);
                if (op.kind === "stroke") {
                    if (strokes.length > 0)
                        strokes = strokes.slice(0, strokes.length - 1);
                    redoStack = redoStack.concat([op]);
                } else if (op.kind === "crop") {
                    crop = op.from;
                    redoStack = redoStack.concat([op]);
                }
            } else {
                needSync = true;
            }
        } else {
            if (redoStack.length > 0) {
                var opR = redoStack[redoStack.length - 1];
                redoStack = redoStack.slice(0, redoStack.length - 1);
                if (opR.kind === "stroke") {
                    strokes = strokes.concat([opR.stroke]);
                    undoStack = undoStack.concat([opR]);
                } else if (opR.kind === "crop") {
                    crop = opR.to;
                    undoStack = undoStack.concat([opR]);
                }
            } else {
                needSync = true;
            }
        }
        if (!res) {
            requestSync();
            return;
        }
        if (typeof res.can_undo === "boolean")
            canUndo = res.can_undo;
        if (typeof res.can_redo === "boolean")
            canRedo = res.can_redo;
        if (typeof res.strokes === "number" && res.strokes !== strokes.length)
            needSync = true;
        if (res.crop && typeof res.crop === "object" && !needSync) {
            var rc = Geo.sanitizeCrop(res.crop, imageWidth, imageHeight);
            if (!Geo.cropEqual(rc, crop))
                needSync = true;
        }
        if (needSync)
            requestSync();
    }

    function adoptSync(res) {
        pendingSyncs = 0;
        if (!res || !sessionActive)
            return;
        if (res.crop && typeof res.crop === "object")
            crop = Geo.sanitizeCrop(res.crop, imageWidth, imageHeight);
        var list = [];
        var src = Array.isArray(res.strokes) ? res.strokes : [];
        for (var i = 0; i < src.length; i++) {
            var s = src[i];
            if (!s || typeof s.color !== "string" || !s.points)
                continue;
            var pts = [];
            for (var j = 0; j < s.points.length; j++) {
                var p = s.points[j];
                if (p && isFinite(p.x) && isFinite(p.y))
                    pts.push({ x: p.x, y: p.y });
            }
            if (pts.length === 0)
                continue;
            var w = Number(s.width);
            list.push({
                color: s.color.toLowerCase(),
                width: isFinite(w) && w > 0 ? w : 1,
                points: pts
            });
        }
        strokes = list;
        undoStack = [];
        redoStack = [];
        pendingCropAcks = 0;
        canUndo = res.can_undo === true;
        canRedo = res.can_redo === true;
    }

    // ------------------------------------------------------------------------
    // edit requests
    // ------------------------------------------------------------------------
    function lim(name, fallback) {
        var l = session ? session.limits : null;
        if (l && typeof l[name] === "number" && isFinite(l[name]))
            return l[name];
        return fallback;
    }

    function totalPoints() {
        var n = 0;
        var list = strokes || [];
        for (var i = 0; i < list.length; i++) {
            if (list[i] && list[i].points)
                n += list[i].points.length;
        }
        return n;
    }

    function commitStroke(stroke) {
        if (!interactive || !sessionActive || !stroke)
            return false;
        if (typeof stroke.color !== "string" || !Geo.isValidColor(stroke.color)) {
            showToast("无效的笔迹颜色", "error");
            return false;
        }
        if (!stroke.points || stroke.points.length === 0)
            return false;
        var w = Number(stroke.width);
        if (!isFinite(w) || w <= 0) {
            showToast("无效的笔迹线宽", "error");
            return false;
        }
        var maxW = lim("max_stroke_width", 4096);
        if (w > maxW)
            w = maxW;
        if (strokes.length >= lim("max_strokes", 1000)) {
            showToast("已达到最大笔迹数量上限", "error");
            return false;
        }
        var perStroke = lim("max_points_per_stroke", 50000);
        var maxTotal = lim("max_total_points", 200000);
        var pts = [];
        for (var i = 0; i < stroke.points.length; i++) {
            var p = stroke.points[i];
            if (!p || typeof p.x !== "number" || typeof p.y !== "number"
                    || !isFinite(p.x) || !isFinite(p.y))
                continue;
            var c = Geo.clampPointToCrop(p.x, p.y, crop, imageWidth, imageHeight);
            pts.push({ x: Geo.roundTo(c.x, 3), y: Geo.roundTo(c.y, 3) });
        }
        if (pts.length === 0)
            return false;
        if (pts.length > perStroke) {
            pts = pts.slice(0, perStroke);
            showToast("单笔笔迹点数已达上限", "info");
        }
        var remaining = maxTotal - totalPoints();
        if (remaining <= 0) {
            showToast("总笔迹点数已达上限", "error");
            return false;
        }
        if (pts.length > remaining) {
            pts = pts.slice(0, remaining);
            showToast("总笔迹点数已达上限", "info");
        }
        if (pts.length === 0)
            return false;
        var wOut = Geo.roundWidthWithin(w, maxW);
        var spec = {
            color: stroke.color.toLowerCase(),
            width: wOut,
            points: pts
        };
        var id = backend.sendRequest("stroke", { stroke: spec });
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        strokes = strokes.concat([spec]);
        undoStack = undoStack.concat([{ kind: "stroke", stroke: spec }]);
        redoStack = [];
        canUndo = true;
        canRedo = false;
        return true;
    }

    function commitCrop(rect) {
        if (!interactive || !sessionActive || !rect)
            return false;
        var r = Geo.sanitizeCrop(rect, imageWidth, imageHeight);
        if (!r || r.w < 1 || r.h < 1)
            return false;
        if (Geo.cropEqual(r, crop))
            return false;
        var prev = { x: crop.x, y: crop.y, w: crop.w, h: crop.h };
        var req = { x: r.x, y: r.y, w: r.w, h: r.h };
        var id = backend.sendRequest("set_crop", { rect: req });
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        pendingCropAcks += 1;
        crop = { x: req.x, y: req.y, w: req.w, h: req.h };
        undoStack = undoStack.concat([{ kind: "crop", from: prev, to: req, reqTo: req }]);
        redoStack = [];
        canUndo = true;
        canRedo = false;
        return true;
    }

    function requestUndo() {
        if (!interactive || !sessionActive || !canUndo)
            return false;
        var id = backend.sendRequest("undo", null);
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        return true;
    }

    function requestRedo() {
        if (!interactive || !sessionActive || !canRedo)
            return false;
        var id = backend.sendRequest("redo", null);
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        return true;
    }

    function requestExport(kind) {
        if (!interactive || !sessionActive)
            return false;
        var id = backend.sendRequest(kind, null);
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        exporting = true;
        exportAck = null;
        closing = "";
        pendingExport = kind;
        return true;
    }

    function requestCopy() {
        return requestExport("copy");
    }

    function requestSave() {
        return requestExport("save");
    }

    function requestCancel() {
        if (!interactive || !sessionActive)
            return false;
        var id = backend.sendRequest("cancel", null);
        if (!id) {
            showToast("与守护进程的连接已断开，正在重连", "error");
            return false;
        }
        closing = "cancel";
        return true;
    }

    function requestSync() {
        if (!sessionActive)
            return false;
        var id = backend.sendRequest("sync", null);
        if (!id)
            return false;
        pendingSyncs += 1;
        return true;
    }

    function resetCrop() {
        if (!sessionActive || !interactive)
            return false;
        return commitCrop({ x: 0, y: 0, w: imageWidth, h: imageHeight });
    }

    // ------------------------------------------------------------------------
    // tool / appearance handlers
    // ------------------------------------------------------------------------
    function setToolMode(mode) {
        if (mode !== "pen" && mode !== "crop")
            return false;
        if (!sessionActive)
            return false;
        if (tool !== mode) {
            if (stage.dragMode !== "")
                stage.cancelPointer();
            tool = mode;
        }
        return true;
    }

    function setColor(hex) {
        if (typeof hex !== "string" || !Geo.isValidColor(hex))
            return false;
        if (!sessionActive)
            return false;
        strokeColor = hex.toLowerCase();
        return true;
    }

    function setStrokeLogicalWidth(n) {
        var w = Number(n);
        if (!isFinite(w) || w <= 0)
            return false;
        if (!sessionActive)
            return false;
        logicalWidth = w;
        return true;
    }

    function showToast(text, kind) {
        toastText = (text === undefined || text === null) ? "" : String(text);
        toastKind = (kind === "success" || kind === "error") ? kind : "info";
        toastVisible = toastText.length > 0;
        lastToast = { text: toastText, kind: toastKind, at: Date.now() };
        if (toastVisible)
            toastTimer.restart();
    }

    // ------------------------------------------------------------------------
    // keyboard
    // ------------------------------------------------------------------------
    function handleKey(event) {
        if (!sessionActive)
            return;
        var mods = event.modifiers;
        var ctrl = (mods & Qt.ControlModifier) !== 0;
        var shift = (mods & Qt.ShiftModifier) !== 0;
        var alt = (mods & Qt.AltModifier) !== 0;
        var meta = (mods & Qt.MetaModifier) !== 0;
        var key = event.key;

        if (key === Qt.Key_Escape) {
            event.accepted = true;
            if (!event.isAutoRepeat)
                requestCancel();
            return;
        }
        if (key === Qt.Key_Tab || key === Qt.Key_Backtab) {
            event.accepted = true;
            if (!event.isAutoRepeat)
                toolbarVisible = !toolbarVisible;
            return;
        }
        if (ctrl && !alt && !meta) {
            if (key === Qt.Key_C && !shift) {
                event.accepted = true;
                if (!event.isAutoRepeat)
                    requestCopy();
                return;
            }
            if (key === Qt.Key_S && !shift) {
                event.accepted = true;
                if (!event.isAutoRepeat)
                    requestSave();
                return;
            }
            if (key === Qt.Key_Z) {
                event.accepted = true;
                if (!event.isAutoRepeat) {
                    if (shift)
                        requestRedo();
                    else
                        requestUndo();
                }
                return;
            }
            if (key === Qt.Key_Y && !shift) {
                event.accepted = true;
                if (!event.isAutoRepeat)
                    requestRedo();
                return;
            }
        }
        if (ctrl || alt || meta)
            return;
        if (key === Qt.Key_B) {
            event.accepted = true;
            if (!event.isAutoRepeat)
                setToolMode("pen");
            return;
        }
        if (key === Qt.Key_C) {
            event.accepted = true;
            if (!event.isAutoRepeat)
                setToolMode("crop");
            return;
        }
        if (key >= Qt.Key_1 && key <= Qt.Key_6) {
            event.accepted = true;
            if (!event.isAutoRepeat) {
                var idx = key - Qt.Key_1;
                if (idx >= 0 && idx < swatchColors.length)
                    setColor(swatchColors[idx]);
            }
            return;
        }
    }

    // ------------------------------------------------------------------------
    // programmatic API (same handlers as pointer/keyboard input; used by tests)
    // ------------------------------------------------------------------------
    function applyStrokePx(stroke) {
        return commitStroke(stroke);
    }

    function applyCropPx(rect) {
        return commitCrop(rect);
    }

    // Pointer-gesture hooks in logical window coordinates; these invoke the
    // same ImageStage handlers as real MouseArea events.
    function pointerPress(x, y) {
        if (isFinite(Number(x)) && isFinite(Number(y)))
            stage.pointerPressed(Number(x), Number(y));
    }

    function pointerMove(x, y) {
        if (isFinite(Number(x)) && isFinite(Number(y)))
            stage.pointerMoved(Number(x), Number(y));
    }

    function pointerRelease(x, y) {
        if (isFinite(Number(x)) && isFinite(Number(y)))
            stage.pointerReleased(Number(x), Number(y));
    }

    function pointerCancel() {
        stage.cancelPointer();
    }

    function pointerDoubleClick(x, y) {
        if (isFinite(Number(x)) && isFinite(Number(y)))
            stage.pointerDoubleClicked(Number(x), Number(y));
    }

    function stateSnapshot() {
        return {
            session_active: sessionActive,
            visible: overlay.visible,
            backing_visible: overlay.backingWindowVisible,
            session_id: session ? session.session_id : null,
            image_width: imageWidth,
            image_height: imageHeight,
            image_url: imageUrl,
            crop: { x: crop.x, y: crop.y, w: crop.w, h: crop.h },
            strokes: strokes,
            stroke_count: strokes.length,
            can_undo: canUndo,
            can_redo: canRedo,
            tool: tool,
            stroke_color: strokeColor,
            logical_width: logicalWidth,
            toolbar_visible: toolbarVisible,
            exporting: exporting,
            closing: closing,
            busy: busy,
            interactive: interactive,
            pending_crop_acks: pendingCropAcks,
            pending_syncs: pendingSyncs,
            toast_visible: toastVisible,
            toast_text: toastText,
            toast_kind: toastKind,
            last_error: lastError,
            connected: backend.connected,
            authenticated: backend.authenticated,
            shortcut_inhibited: inhibitor.active,
            key_focus: keyScope.activeFocus,
            target_screen: targetScreen ? targetScreen.name : null,
            output_scale: outputScale,
            window_width: overlay.width,
            window_height: overlay.height,
            display_rect: stage.disp
                ? { x: stage.disp.x, y: stage.disp.y, w: stage.disp.w, h: stage.disp.h }
                : null,
            image_ready: stage.imageReady,
            dragging_new_crop: stage.draggingNewCrop,
            drag_mode: stage.dragMode,
            preview_rect: stage.previewRect,
            active_points: stage.activeStroke && stage.activeStroke.points
                ? stage.activeStroke.points.length : 0,
            undo_depth: undoStack.length,
            redo_depth: redoStack.length,
            toolbar_shown: toolbar.shown,
            toolbar_width: toolbar.width,
            toolbar_height: toolbar.height,
            toast_width: toast.width,
            toast_height: toast.height,
            selection_rect: (stage.disp && crop)
                ? Geo.imageRectToScreen(stage.disp, stage.previewRect ? stage.previewRect : crop)
                : null,
            stage_size: { w: stage.width, h: stage.height },
            // --- additive fields for the rewritten UI -------------------------
            link_ready: linkReady,
            pending_export: pendingExport,
            toolbar_rect: toolbar.shown
                ? { x: toolbar.x, y: toolbar.y, w: toolbar.width, h: toolbar.height }
                : null,
            toolbar_placement: toolbar.placement,
            toolbar_flipped: toolbar.placement === "above",
            toolbar_clamped_x: !!(toolbar.layout && toolbar.layout.valid
                && toolbar.layout.clampedX),
            toolbar_gap: Geo.ANCHOR_GAP,
            toolbar_tick_x: toolbar.tickX,
            toolbar_tick_visible: toolbar.tickVisible,
            toolbar_anchor: toolbar.anchorRect
                ? { x: toolbar.anchorRect.x, y: toolbar.anchorRect.y,
                    w: toolbar.anchorRect.w, h: toolbar.anchorRect.h }
                : null,
            toolbar_busy_action: toolbar.busyAction,
            badge_rect: stage.badgeRect,
            badge_above: stage.badgeAbove,
            swatch_colors: swatchColors,
            theme_source: Theme.paletteSource,
            theme_applied: Theme.paletteSource === "session",
            theme_tokens: Theme.tokensHex(),
            theme_alphas: Theme.tokensAlpha(),
            theme_metrics: Theme.metrics
        };
    }
}
