import QtQuick
import Quickshell
import Quickshell.Io

// Line-delimited JSON transport between the UI and the Proxima daemon.
// Handles hello/reconnect, request ids and pending-ack correlation; all
// document/state decisions live in OverlayWindow.qml.
QtObject {
    id: backend

    property string socketPath: ""
    property string token: ""
    property bool autoConnect: true
    property bool connected: false
    property bool authenticated: false
    property int nextId: 1
    property var pending: ({})
    property real retryDelay: 300

    signal helloOk()
    signal sessionReceived(var session)
    signal ackReceived(var ack)
    signal closedReceived(var msg)
    signal disconnected()

    Component.onCompleted: {
        var p = Quickshell.env("PROXIMA_UI_SOCKET");
        var t = Quickshell.env("PROXIMA_UI_TOKEN");
        if (typeof p === "string" && p.length > 0)
            socketPath = p;
        if (typeof t === "string")
            token = t;
        if (socketPath.length > 0) {
            sock.connected = true;
        } else {
            console.warn("proxima-ui: PROXIMA_UI_SOCKET not set; UI stays idle");
        }
    }

    onSocketPathChanged: {
        if (socketPath.length > 0 && autoConnect) {
            if (sock.connected)
                sock.connected = false;
            retryDelay = 300;
            reconnectTimer.restart();
        }
    }

    function writeRaw(obj) {
        if (!sock.connected)
            return false;
        var line = JSON.stringify(obj) + "\n";
        sock.write(line);
        sock.flush();
        return true;
    }

    function sendHello() {
        return writeRaw({
            type: "hello",
            id: 0,
            role: "ui",
            token: backend.token,
            version: 1,
            pid: null
        });
    }

    // Send a request carrying a monotonically increasing id (>= 1). Returns the
    // id, or 0 when the socket is not connected. `extra` supplies the payload
    // fields (e.g. { stroke: ... } / { rect: ... }); it is kept as ack metadata.
    function sendRequest(type, extra) {
        if (!sock.connected)
            return 0;
        var id = nextId;
        nextId = id + 1;
        var msg = { type: type, id: id };
        var meta = {};
        if (extra) {
            for (var k in extra) {
                if (k === "type" || k === "id")
                    continue;
                msg[k] = extra[k];
                meta[k] = extra[k];
            }
        }
        pending[id] = { type: type, meta: meta };
        if (!writeRaw(msg)) {
            delete pending[id];
            return 0;
        }
        return id;
    }

    // One-way latency marker; has no id and never receives an ack.
    function sendShown(elapsedMs) {
        if (!sock.connected)
            return false;
        var ms = (typeof elapsedMs === "number" && isFinite(elapsedMs))
            ? Math.max(0, Math.round(elapsedMs)) : null;
        return writeRaw({ type: "shown", elapsed_ms: ms });
    }

    function handleState() {
        var c = sock.connected;
        connected = c;
        if (c) {
            authenticated = false;
            retryDelay = 300;
            reconnectTimer.stop();
            pending = ({});
            nextId = 1;
            sendHello();
        } else {
            authenticated = false;
            pending = ({});
            backend.disconnected();
            scheduleReconnect();
        }
    }

    function scheduleReconnect() {
        if (!autoConnect || socketPath.length === 0)
            return;
        if (reconnectTimer.running)
            return;
        reconnectTimer.interval = Math.round(retryDelay);
        retryDelay = Math.min(retryDelay * 1.6, 2000);
        reconnectTimer.restart();
    }

    function handleLine(line) {
        var text = String(line).trim();
        if (text.length === 0)
            return;
        var msg;
        try {
            msg = JSON.parse(text);
        } catch (e) {
            console.warn("proxima-ui: ignoring malformed daemon line");
            return;
        }
        if (!msg || typeof msg !== "object")
            return;
        switch (msg.type) {
        case "hello_ok":
            authenticated = true;
            backend.helloOk();
            break;
        case "session":
            if (msg.session && typeof msg.session === "object")
                backend.sessionReceived(msg.session);
            break;
        case "ack":
            handleAck(msg);
            break;
        case "closed":
            backend.closedReceived({
                reason: typeof msg.reason === "string" ? msg.reason : "",
                path: typeof msg.path === "string" ? msg.path : "",
                backend: typeof msg.backend === "string" ? msg.backend : "",
                message: typeof msg.message === "string" ? msg.message : ""
            });
            break;
        default:
            break;
        }
    }

    function handleAck(msg) {
        var id = msg.id;
        var entry = pending[id];
        if (!entry) {
            // id 0 is the hello handshake, which is not tracked in `pending`.
            if (id === 0 && msg.ok !== true && msg.error)
                console.warn("proxima-ui: hello rejected: " + (msg.error.message || msg.error.code || ""));
            return;
        }
        delete pending[id];
        backend.ackReceived({
            id: id,
            type: entry.type,
            ok: msg.ok === true,
            result: (msg.result === undefined || msg.result === null) ? null : msg.result,
            error: (msg.error && typeof msg.error === "object") ? msg.error : null,
            meta: entry.meta || null
        });
    }

    property Socket sock: Socket {
        id: sock
        path: backend.socketPath
        connected: false
        parser: SplitParser {
            splitMarker: "\n"
            onRead: data => backend.handleLine(data)
        }
        onConnectionStateChanged: backend.handleState()
        onError: (error) => {
            if (!sock.connected)
                backend.scheduleReconnect();
        }
    }

    property Timer reconnectTimer: Timer {
        id: reconnectTimer
        interval: 300
        repeat: false
        onTriggered: {
            if (!sock.connected) {
                sock.connected = true;
                backend.scheduleReconnect();
            }
        }
    }
}
