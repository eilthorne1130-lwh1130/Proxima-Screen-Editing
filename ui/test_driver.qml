import QtQuick
import Quickshell
import Quickshell.Io

// Test-only driver. Loaded by OverlayWindow only when PROXIMA_TEST_HARNESS=1
// and the build embedded this file (cargo feature `test-harness`).
// Optionally exposes a line-delimited JSON control socket at
// PROXIMA_TEST_CONTROL_SOCKET for external tests:
//   {"cmd":"state"}                             -> {"ok":true,"state":{...}}
//   {"cmd":"showSession","session":{...}}       -> {"ok":true}
//   {"cmd":"applyStrokePx","stroke":{...}}      -> {"ok":true,"result":bool}
//   {"cmd":"applyCropPx","rect":{...}}          -> {"ok":true,"result":bool}
//   {"cmd":"requestUndo"|"requestRedo"|"requestCopy"|"requestSave"|"requestCancel"}
//   {"cmd":"setToolMode","mode":"pen"|"crop"}
//   {"cmd":"setColor","color":"#rrggbb"}
//   {"cmd":"setStrokeLogicalWidth","width":4}
//   {"cmd":"resetCrop"} | {"cmd":"hide"} | {"cmd":"showToast","text":"..","kind":"info"}
//   {"cmd":"key","key":"Z","modifiers":["ctrl","shift"]}  -> {"ok":true,"accepted":bool}
QtObject {
    id: driver

    property var overlay: null
    property string controlPath: ""

    function attach(o) {
        overlay = o;
        console.log("proxima-test-driver: attached");
        var p = Quickshell.env("PROXIMA_TEST_CONTROL_SOCKET");
        if (typeof p === "string" && p.length > 0) {
            controlPath = p;
            server.path = p;
            server.active = true;
            console.log("proxima-test-driver: control socket " + p);
        }
    }

    function keyCode(name) {
        if (name === "Escape")
            return Qt.Key_Escape;
        if (name === "Tab")
            return Qt.Key_Tab;
        if (name === "Backtab")
            return Qt.Key_Backtab;
        if (name === "Enter" || name === "Return")
            return Qt.Key_Return;
        if (name.length === 1) {
            var up = name.toUpperCase();
            if (up >= "1" && up <= "6")
                return Qt.Key_1 + (up.charCodeAt(0) - "1".charCodeAt(0));
            if (up >= "A" && up <= "Z")
                return Qt.Key_A + (up.charCodeAt(0) - "A".charCodeAt(0));
        }
        return -1;
    }

    function dispatch(msg) {
        if (!msg || typeof msg !== "object")
            return { ok: false, error: "invalid command" };
        if (!overlay)
            return { ok: false, error: "overlay not attached yet" };
        var cmd = msg.cmd || msg.type || "";
        switch (cmd) {
        case "ping":
            return { ok: true, pong: true };
        case "state":
            return { ok: true, state: overlay.stateSnapshot() };
        case "showSession":
            overlay.showSession(msg.session || msg);
            return { ok: true };
        case "applyStrokePx":
            return { ok: true, result: overlay.applyStrokePx(msg.stroke || msg) };
        case "applyCropPx":
            return { ok: true, result: overlay.applyCropPx(msg.rect || msg) };
        case "pointerPress":
            overlay.pointerPress(msg.x, msg.y);
            return { ok: true };
        case "pointerMove":
            overlay.pointerMove(msg.x, msg.y);
            return { ok: true };
        case "pointerRelease":
            overlay.pointerRelease(msg.x, msg.y);
            return { ok: true };
        case "pointerCancel":
            overlay.pointerCancel();
            return { ok: true };
        case "pointerDoubleClick":
            overlay.pointerDoubleClick(msg.x, msg.y);
            return { ok: true };
        case "requestUndo":
            return { ok: true, result: overlay.requestUndo() };
        case "requestRedo":
            return { ok: true, result: overlay.requestRedo() };
        case "requestCopy":
            return { ok: true, result: overlay.requestCopy() };
        case "requestSave":
            return { ok: true, result: overlay.requestSave() };
        case "requestCancel":
            return { ok: true, result: overlay.requestCancel() };
        case "requestSync":
            return { ok: true, result: overlay.requestSync() };
        case "setToolMode":
            return { ok: true, result: overlay.setToolMode(msg.mode) };
        case "setColor":
            return { ok: true, result: overlay.setColor(msg.color) };
        case "setStrokeLogicalWidth":
            return { ok: true, result: overlay.setStrokeLogicalWidth(
                msg.width !== undefined ? msg.width : msg.logical_width) };
        case "resetCrop":
            return { ok: true, result: overlay.resetCrop() };
        case "hide":
            overlay.hideAndClear();
            return { ok: true };
        case "showToast":
            overlay.showToast(msg.text, msg.kind);
            return { ok: true };
        case "key": {
            var code = keyCode(String(msg.key || ""));
            if (code < 0)
                return { ok: false, error: "unknown key: " + msg.key };
            var mods = 0;
            var list = msg.modifiers || [];
            if (typeof list === "string")
                list = list.split("+");
            for (var i = 0; i < list.length; i++) {
                var m = String(list[i]).toLowerCase();
                if (m === "ctrl" || m === "control")
                    mods |= Qt.ControlModifier;
                else if (m === "shift")
                    mods |= Qt.ShiftModifier;
                else if (m === "alt")
                    mods |= Qt.AltModifier;
                else if (m === "meta" || m === "super")
                    mods |= Qt.MetaModifier;
            }
            var ev = {
                key: code,
                modifiers: mods,
                isAutoRepeat: msg.autoRepeat === true,
                accepted: false
            };
            overlay.handleKey(ev);
            return { ok: true, accepted: ev.accepted };
        }
        default:
            return { ok: false, error: "unknown command: " + cmd };
        }
    }

    function handleCommand(sock, line) {
        var text = String(line).trim();
        if (text.length === 0)
            return;
        var reply;
        try {
            reply = dispatch(JSON.parse(text));
        } catch (e) {
            reply = { ok: false, error: String(e) };
        }
        if (sock && sock.connected) {
            sock.write(JSON.stringify(reply) + "\n");
            sock.flush();
        }
    }

    property SocketServer server: SocketServer {
        id: server
        active: false
        path: ""
        handler: Component {
            Socket {
                id: cli
                onConnectedChanged: if (!cli.connected) cli.destroy()
                parser: SplitParser {
                    splitMarker: "\n"
                    onRead: data => driver.handleCommand(cli, data)
                }
            }
        }
    }
}
