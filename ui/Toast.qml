import QtQuick
import "theme"

// Non-blocking status toast (top-center). Purely visual: no MouseArea, so it
// never steals pointer input from the stage or toolbar.
Item {
    id: toastRoot

    property string text: ""
    property string kind: "info"      // "success" | "info" | "error"
    property bool shown: false
    property real windowWidth: 1600

    readonly property string iconSource: kind === "success" ? "icons/success.svg"
        : (kind === "error" ? "icons/error.svg" : "icons/info.svg")
    readonly property real maxTextWidth: Math.max(160, Math.min(640, windowWidth - 24 - 48))
    readonly property real labelWidth: Math.min(Math.ceil(metrics.advanceWidth), maxTextWidth)
    readonly property bool active: shown && text.length > 0

    width: 48 + labelWidth
    height: 38
    x: Math.max(12, Math.round((windowWidth - width) / 2))
    y: 20
    opacity: active ? 1 : 0
    visible: opacity > 0
    scale: active ? 1.0 : 0.98
    transform: Translate {
        id: toastShift
        y: toastRoot.active ? 0 : -6
        Behavior on y { NumberAnimation { duration: 180; easing.type: Easing.OutCubic } }
    }
    Behavior on opacity { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }
    Behavior on scale { NumberAnimation { duration: 180; easing.type: Easing.OutCubic } }

    TextMetrics {
        id: metrics
        font.family: Theme.fontFamilySans
        font.pixelSize: Theme.fontSizeNormal
        font.weight: Font.Medium
        text: toastRoot.text
    }

    Rectangle {
        anchors.fill: panel
        anchors.topMargin: 2
        anchors.leftMargin: -2
        anchors.rightMargin: -2
        anchors.bottomMargin: -4
        radius: 14
        color: Theme.shadowStrong
    }

    Rectangle {
        id: panel
        anchors.fill: parent
        radius: 12
        antialiasing: true
        color: Theme.toastFill(toastRoot.kind)
        border.width: 1
        border.color: Theme.toastBorder(toastRoot.kind)

        Row {
            anchors.left: parent.left
            anchors.leftMargin: 12
            anchors.verticalCenter: parent.verticalCenter
            spacing: 8

            Icon {
                anchors.verticalCenter: parent.verticalCenter
                width: 16
                height: 16
                size: 16
                source: toastRoot.iconSource
                color: Theme.statusColor(toastRoot.kind)
            }
            Text {
                width: toastRoot.labelWidth
                height: 20
                verticalAlignment: Text.AlignVCenter
                text: toastRoot.text
                color: Theme.text
                font.family: Theme.fontFamilySans
                font.pixelSize: Theme.fontSizeNormal
                font.weight: Font.Medium
                wrapMode: Text.NoWrap
                elide: Text.ElideMiddle
                maximumLineCount: 1
                textFormat: Text.PlainText
            }
        }
    }
}
