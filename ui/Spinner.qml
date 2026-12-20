import QtQuick
import "theme"

// Small indeterminate activity spinner used in buttons and while the session
// image is loading.
Item {
    id: root

    property color color: Theme.text
    property real size: 16
    property bool running: true

    width: size
    height: size

    Icon {
        anchors.fill: parent
        source: "icons/spinner.svg"
        color: root.color
        size: root.size
    }

    RotationAnimation on rotation {
        from: 0
        to: 360
        duration: 900
        loops: Animation.Infinite
        running: root.running
    }
}
