import QtQuick
import QtQuick.Effects
import "theme"

// Monochrome SVG icon tinted with a theme color. All icon assets are authored
// as pure white masks; MultiEffect applies the requested color while keeping
// the source alpha (anti-aliased) shape.
Item {
    id: root

    property string source: ""
    property color color: Theme.text
    property real size: 18

    width: size
    height: size

    Image {
        id: img
        anchors.fill: parent
        source: root.source.length > 0 ? Qt.resolvedUrl(root.source) : ""
        sourceSize.width: Math.round(root.size * 2)
        sourceSize.height: Math.round(root.size * 2)
        fillMode: Image.PreserveAspectFit
        smooth: true
        cache: true
        visible: false
    }

    MultiEffect {
        anchors.fill: parent
        source: img
        colorization: 1.0
        colorizationColor: root.color
        autoPaddingEnabled: false
    }
}
