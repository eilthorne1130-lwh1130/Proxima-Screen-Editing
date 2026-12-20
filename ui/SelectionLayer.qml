import QtQuick
import "theme"
import "js/geometry.js" as Geo

// Crop-selection visuals: dimmed exterior, dual-stroke border, eight handles
// and the selection-attached size badge. Purely visual except for the badge's
// reset button; pointer interaction lives in ImageStage's MouseArea underneath.
Item {
    id: layer

    property var displayRect: null      // logical {x,y,w,h} of the image
    property int imageWidth: 0
    property int imageHeight: 0
    property var crop: null             // committed crop, image px
    property var previewRect: null      // in-progress crop, image px, or null
    property string tool: "pen"
    property bool sessionActive: false
    property bool busy: false
    property bool canReset: false
    property real winWidth: 0
    property real winHeight: 0
    property bool dragging: false       // any stage drag in progress
    property string hoverHandle: ""
    property string activeHandle: ""

    signal resetRequested()

    readonly property var effectiveRect: previewRect ? previewRect : crop
    readonly property bool hasRect: !!displayRect && !!effectiveRect
        && effectiveRect.w > 0 && effectiveRect.h > 0
    readonly property var sel: hasRect ? Geo.imageRectToScreen(displayRect, effectiveRect)
        : { x: 0, y: 0, w: 0, h: 0 }
    readonly property bool fullCrop: Geo.isFullCrop(effectiveRect, imageWidth, imageHeight)
    // Full-image crop without an active drag means "no selection yet": draw
    // neither dimming nor selection chrome in that state.
    readonly property bool hasSelection: hasRect
        && (previewRect !== null || !fullCrop)
    readonly property bool showDim: sessionActive && hasSelection
    readonly property bool showSelectionChrome: sessionActive && hasSelection
        && tool === "crop"
    readonly property var dims: {
        if (!hasRect || !displayRect)
            return { top: null, bottom: null, left: null, right: null };
        var d = displayRect;
        var r = sel;
        var dRight = d.x + d.w;
        var dBottom = d.y + d.h;
        return {
            top: { x: d.x, y: d.y, w: d.w, h: Math.max(0, Math.min(d.h, r.y - d.y)) },
            bottom: { x: d.x, y: r.y + r.h, w: d.w,
                      h: Math.max(0, Math.min(d.h, dBottom - (r.y + r.h))) },
            left: { x: d.x, y: r.y, w: Math.max(0, Math.min(d.w, r.x - d.x)), h: r.h },
            right: { x: r.x + r.w, y: r.y,
                     w: Math.max(0, Math.min(d.w, dRight - (r.x + r.w))), h: r.h }
        };
    }
    readonly property var badgeLayout: Geo.anchorBadge(sel, badge.width, badge.height,
        winWidth, winHeight)
    readonly property var badgeRect: (showSelectionChrome && badgeLayout.valid)
        ? { x: badge.x, y: badge.y, w: badge.width, h: badge.height }
        : { x: 0, y: 0, w: 0, h: 0 }

    // --- dimmed exterior (clipped to the displayed image) --------------------
    Item {
        id: dimGroup
        anchors.fill: parent
        opacity: layer.showDim ? 1 : 0
        visible: opacity > 0
        Behavior on opacity { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }

        Rectangle {
            visible: layer.dims.top && layer.dims.top.h > 0
            x: layer.dims.top ? layer.dims.top.x : 0
            y: layer.dims.top ? layer.dims.top.y : 0
            width: layer.dims.top ? layer.dims.top.w : 0
            height: layer.dims.top ? layer.dims.top.h : 0
            color: Theme.scrim
        }
        Rectangle {
            visible: layer.dims.bottom && layer.dims.bottom.h > 0
            x: layer.dims.bottom ? layer.dims.bottom.x : 0
            y: layer.dims.bottom ? layer.dims.bottom.y : 0
            width: layer.dims.bottom ? layer.dims.bottom.w : 0
            height: layer.dims.bottom ? layer.dims.bottom.h : 0
            color: Theme.scrim
        }
        Rectangle {
            visible: layer.dims.left && layer.dims.left.w > 0
            x: layer.dims.left ? layer.dims.left.x : 0
            y: layer.dims.left ? layer.dims.left.y : 0
            width: layer.dims.left ? layer.dims.left.w : 0
            height: layer.dims.left ? layer.dims.left.h : 0
            color: Theme.scrim
        }
        Rectangle {
            visible: layer.dims.right && layer.dims.right.w > 0
            x: layer.dims.right ? layer.dims.right.x : 0
            y: layer.dims.right ? layer.dims.right.y : 0
            width: layer.dims.right ? layer.dims.right.w : 0
            height: layer.dims.right ? layer.dims.right.h : 0
            color: Theme.scrim
        }
    }

    // --- selection chrome (border, handles, size badge) ----------------------
    Item {
        id: chrome
        anchors.fill: parent
        opacity: layer.showSelectionChrome ? 1 : 0
        visible: opacity > 0.005
        Behavior on opacity { NumberAnimation { duration: 120; easing.type: Easing.OutCubic } }

        // Dark outer halo keeps the bright border readable on any screenshot.
        Rectangle {
            x: layer.sel.x - 1
            y: layer.sel.y - 1
            width: layer.sel.w + 2
            height: layer.sel.h + 2
            color: "transparent"
            border.width: 1
            border.color: Theme.selectionHalo
            antialiasing: true
        }

        // Selection border: focus while live-dragging, accent once committed.
        Rectangle {
            x: layer.sel.x
            y: layer.sel.y
            width: layer.sel.w
            height: layer.sel.h
            color: "transparent"
            border.width: 2
            border.color: layer.dragging ? Theme.focus : Theme.accent
            antialiasing: true
            Behavior on border.color { ColorAnimation { duration: 120; easing.type: Easing.OutCubic } }
        }

        // Eight handles.
        Repeater {
            model: layer.showSelectionChrome ? Geo.handleCenters(layer.sel) : []
            delegate: Item {
                id: handleItem
                required property var modelData
                readonly property bool hot: modelData.id === layer.activeHandle
                    || (!layer.dragging && modelData.id === layer.hoverHandle)
                width: 12
                height: 12
                x: modelData.x - width / 2
                y: modelData.y - height / 2

                Rectangle {
                    anchors.centerIn: parent
                    width: 12
                    height: 12
                    radius: 3.5
                    color: Theme.handleHalo
                    antialiasing: true
                }
                Rectangle {
                    anchors.centerIn: parent
                    width: 10
                    height: 10
                    radius: 2.5
                    color: handleItem.hot ? Theme.accent : Theme.text
                    border.width: 1.5
                    border.color: handleItem.hot ? Theme.onAccentColor : Theme.accent
                    antialiasing: true
                    scale: handleItem.hot ? 1.2 : 1.0
                    Behavior on scale { NumberAnimation { duration: 100; easing.type: Easing.OutQuad } }
                    Behavior on color { ColorAnimation { duration: 100; easing.type: Easing.OutCubic } }
                    Behavior on border.color { ColorAnimation { duration: 100; easing.type: Easing.OutCubic } }
                }
            }
        }

        // --- size badge (above-left of the selection, else inside top) -------
        Item {
            id: badge
            visible: layer.showSelectionChrome
            width: badgePanel.width
            height: badgePanel.height
            x: layer.badgeLayout.valid ? layer.badgeLayout.x : 0
            y: layer.badgeLayout.valid ? layer.badgeLayout.y : 0

            Rectangle {
                anchors.fill: badgePanel
                anchors.leftMargin: -4
                anchors.rightMargin: -4
                anchors.topMargin: -2
                anchors.bottomMargin: -6
                radius: 12
                color: Theme.badgeShadow
            }

            Rectangle {
                id: badgePanel
                width: badgeRow.implicitWidth + 14
                height: 28
                radius: 8
                antialiasing: true
                gradient: Gradient {
                    GradientStop { position: 0.0; color: Theme.badgeTop }
                    GradientStop { position: 1.0; color: Theme.surfaceElevated }
                }
                border.width: 1
                border.color: Theme.badgeBorder

                Rectangle {
                    x: 8
                    y: 1
                    width: parent.width - 16
                    height: 1
                    color: Theme.topHighlight
                }

                // Swallow clicks on the badge body so they never reach the stage.
                MouseArea {
                    anchors.fill: parent
                    acceptedButtons: Qt.AllButtons
                    hoverEnabled: true
                    onPressed: (mouse) => { mouse.accepted = true; }
                }

                Row {
                    id: badgeRow
                    anchors.centerIn: parent
                    spacing: 0

                    Text {
                        height: 22
                        verticalAlignment: Text.AlignVCenter
                        text: layer.hasRect ? String(Math.round(layer.effectiveRect.w)) : "0"
                        color: Theme.text
                        font.family: Theme.fontFamilyMono
                        font.pixelSize: Theme.fontSizeNumeric
                        font.weight: Font.Medium
                    }
                    Item {
                        width: 16
                        height: 22
                        Text {
                            anchors.centerIn: parent
                            text: "\u00d7"
                            color: Theme.textMuted
                            font.family: Theme.fontFamilySans
                            font.pixelSize: 11
                        }
                    }
                    Text {
                        height: 22
                        verticalAlignment: Text.AlignVCenter
                        text: layer.hasRect ? String(Math.round(layer.effectiveRect.h)) : "0"
                        color: Theme.text
                        font.family: Theme.fontFamilyMono
                        font.pixelSize: Theme.fontSizeNumeric
                        font.weight: Font.Medium
                    }
                    Item {
                        width: 19
                        height: 22
                        Text {
                            anchors.centerIn: parent
                            text: "px"
                            color: Theme.textMuted
                            font.family: Theme.fontFamilyMono
                            font.pixelSize: 10
                        }
                    }
                    Item {
                        width: 6
                        height: 22
                    }
                    Rectangle {
                        anchors.verticalCenter: parent.verticalCenter
                        width: 1
                        height: 14
                        color: Theme.borderSubtle
                    }
                    Item {
                        width: 6
                        height: 22
                    }
                    Rectangle {
                        id: resetBtn
                        property bool resetEnabled: layer.canReset && !layer.busy
                            && layer.showSelectionChrome
                        anchors.verticalCenter: parent.verticalCenter
                        width: resetRow.implicitWidth + 12
                        height: 22
                        radius: 6
                        antialiasing: true
                        color: resetArea.pressed && resetArea.containsMouse && resetEnabled
                            ? Theme.surfaceActive
                            : (resetArea.containsMouse && resetEnabled
                               ? Theme.surfaceHover : Theme.surfaceVariant)
                        border.width: 1
                        border.color: !resetEnabled ? Theme.borderSubtle
                            : resetArea.pressed ? Theme.borderStrong
                            : resetArea.containsMouse ? Theme.border : Theme.borderSubtle
                        opacity: resetEnabled ? 1 : 0.38
                        Behavior on color { ColorAnimation { duration: Theme.animFast } }
                        Behavior on border.color { ColorAnimation { duration: Theme.animFast } }

                        Row {
                            id: resetRow
                            anchors.centerIn: parent
                            spacing: 3
                            Icon {
                                width: 12
                                height: 12
                                size: 12
                                source: "icons/reset.svg"
                                color: resetArea.containsMouse && resetBtn.resetEnabled
                                    ? Theme.text : Theme.textSecondary
                            }
                            Text {
                                height: 18
                                verticalAlignment: Text.AlignVCenter
                                text: "重置"
                                color: resetArea.containsMouse && resetBtn.resetEnabled
                                    ? Theme.text : Theme.textSecondary
                                font.family: Theme.fontFamilySans
                                font.pixelSize: 11
                                font.weight: Font.Medium
                            }
                        }
                        MouseArea {
                            id: resetArea
                            anchors.fill: parent
                            enabled: resetBtn.resetEnabled
                            hoverEnabled: true
                            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                            onClicked: layer.resetRequested()
                        }
                    }
                }
            }
        }
    }
}
