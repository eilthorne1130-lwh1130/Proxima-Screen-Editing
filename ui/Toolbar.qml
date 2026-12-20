import QtQuick
import "theme"
import "js/geometry.js" as Geo

// Selection-attached editing toolbar. Its position is computed by
// Geo.anchorToolbar(): directly below the selection when there is room, flipped
// above when near the bottom edge, and inside the selection bottom for tall or
// full-screen selections. Width stays constant (679 × 48) so switching tools
// never shifts the panel under the pointer.
Item {
    id: toolbarRoot

    // --- inputs ---------------------------------------------------------------
    property bool shown: false
    property bool interactive: false   // session active, connected and not busy
    property string busyAction: ""     // "" | "copy" | "save" | "cancel"
    property string tool: "pen"
    property string strokeColor: "#ef4444"
    property int logicalWidth: 4
    property bool canUndo: false
    property bool canRedo: false
    property var anchorRect: null      // logical window rect of the selection
    property real windowWidth: 0
    property real windowHeight: 0

    // --- signals (same contract as before) -----------------------------------
    signal cropClicked()
    signal penClicked()
    signal colorSelected(string hex)
    signal widthSelected(int logicalWidth)
    signal undoClicked()
    signal redoClicked()
    signal copyClicked()
    signal saveClicked()
    signal closeClicked()

    readonly property var swatches: [
        { hex: "#ef4444", label: "红色" },
        { hex: "#f59e0b", label: "橙色" },
        { hex: "#22c55e", label: "绿色" },
        { hex: "#3b82f6", label: "蓝色" },
        { hex: "#ffffff", label: "白色" },
        { hex: "#111827", label: "黑色" }
    ]
    readonly property var widthChoices: [2, 4, 8]

    // --- anchored layout ------------------------------------------------------
    readonly property var layout: Geo.anchorToolbar(anchorRect, width, height,
        windowWidth, windowHeight)
    readonly property string placement: layout.valid ? layout.placement : "hidden"
    readonly property real tickX: layout.valid ? layout.tickX : 0
    readonly property bool tickVisible: layout.valid && layout.tickVisible

    width: panel.width
    height: panel.height
    x: layout.valid ? layout.x : 0
    y: layout.valid ? layout.y : 0
    visible: opacity > 0
    opacity: shown ? 1 : 0
    enabled: shown
    clip: false
    scale: shown ? 1 : 0.97
    transformOrigin: toolbarRoot.placement === "above" ? Item.Bottom : Item.Top
    transform: Translate {
        id: slide
        y: toolbarRoot.shown ? 0 : (toolbarRoot.placement === "above" ? -4 : 4)
        Behavior on y { NumberAnimation { duration: 180; easing.type: Easing.OutCubic } }
    }
    Behavior on opacity { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }
    Behavior on scale { NumberAnimation { duration: 180; easing.type: Easing.OutCubic } }

    // --- tooltip state --------------------------------------------------------
    property string _hoverKey: ""
    property string tooltipLabel: ""
    property string tooltipShortcut: ""
    property real tooltipAnchorX: 0
    property bool tooltipVisible: false

    function requestTooltip(key, label, shortcut, sceneX) {
        if (!toolbarRoot.shown || !toolbarRoot.interactive)
            return;
        toolbarRoot._hoverKey = key;
        toolbarRoot.tooltipLabel = label;
        toolbarRoot.tooltipShortcut = shortcut || "";
        toolbarRoot.tooltipAnchorX = sceneX;
        tipTimer.restart();
    }

    function clearTooltip(key) {
        if (key !== toolbarRoot._hoverKey)
            return;
        toolbarRoot._hoverKey = "";
        tipTimer.stop();
        toolbarRoot.tooltipVisible = false;
    }

    function _showTooltip() {
        if (toolbarRoot._hoverKey === "" || !toolbarRoot.shown || !toolbarRoot.interactive)
            return;
        toolbarRoot.tooltipVisible = true;
    }

    function _hideTooltip() {
        tipTimer.stop();
        toolbarRoot.tooltipVisible = false;
    }

    onShownChanged: if (!shown) _hideTooltip()
    onInteractiveChanged: if (!interactive) _hideTooltip()

    Timer {
        id: tipTimer
        interval: 450
        repeat: false
        onTriggered: toolbarRoot._showTooltip()
    }

    // --- inline controls ------------------------------------------------------
    component ToolButton: Rectangle {
        id: btn
        property string iconSource: ""
        property bool active: false
        property bool usable: true
        signal clicked()
        signal hovered(bool on, real sceneX)

        width: 36
        height: 36
        radius: 8
        antialiasing: true
        readonly property bool hoveredNow: area.containsMouse && area.enabled
        readonly property bool pressedNow: area.pressed && hoveredNow && usable
        color: !usable ? (active ? Theme.selectionTint : "transparent")
            : active ? (pressedNow ? Theme.selectionTintPressed
                      : (hoveredNow ? Theme.selectionTintHover : Theme.selectionTint))
            : (pressedNow ? Theme.surfaceActive : (hoveredNow ? Theme.surfaceHover : "transparent"))
        border.width: active ? 1.5 : 0
        border.color: active ? Theme.accent : "transparent"
        opacity: usable ? 1 : (active ? 0.62 : 0.40)
        scale: pressedNow ? 0.96 : 1.0
        Behavior on color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on border.color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on scale { NumberAnimation { duration: 100; easing.type: Easing.OutQuad } }

        Icon {
            anchors.centerIn: parent
            source: btn.iconSource
            color: Theme.text
            size: 18
        }
        MouseArea {
            id: area
            anchors.fill: parent
            hoverEnabled: true
            enabled: btn.usable
            acceptedButtons: Qt.LeftButton
            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
            onEntered: btn.hovered(true, mapToItem(null, width / 2, 0).x)
            onExited: btn.hovered(false, 0)
            onPressed: btn.hovered(false, 0)
            onClicked: btn.clicked()
        }
    }

    component Swatch: Item {
        id: sw
        property string swatchColor: "#ef4444"
        property bool selected: false
        property bool usable: true
        signal clicked()
        signal hovered(bool on, real sceneX)

        width: 28
        height: 36
        opacity: usable ? 1 : 0.40

        Rectangle {
            anchors.centerIn: parent
            width: 28
            height: 28
            radius: 8
            antialiasing: true
            color: swArea.pressed && swArea.containsMouse && sw.usable ? Theme.surfaceActive
                : (swArea.containsMouse && sw.usable && !sw.selected ? Theme.surfaceHover : "transparent")
            border.width: sw.selected ? 2 : 1
            border.color: sw.selected ? Theme.accent
                : (swArea.containsMouse && sw.usable ? Theme.borderSubtle : "transparent")
            Behavior on color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
            Behavior on border.color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        }
        Rectangle {
            anchors.centerIn: parent
            width: 18
            height: 18
            radius: 6
            color: sw.swatchColor
            border.width: 1
            border.color: Theme.swatchBorder
            antialiasing: true
        }
        MouseArea {
            id: swArea
            anchors.fill: parent
            hoverEnabled: true
            enabled: sw.usable
            acceptedButtons: Qt.LeftButton
            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
            onEntered: sw.hovered(true, mapToItem(null, width / 2, 0).x)
            onExited: sw.hovered(false, 0)
            onPressed: sw.hovered(false, 0)
            onClicked: sw.clicked()
        }
    }

    component WidthButton: Rectangle {
        id: wb
        property int logicalWidth: 4
        property bool selected: false
        property bool usable: true
        signal clicked()
        signal hovered(bool on, real sceneX)

        width: 30
        height: 36
        radius: 8
        antialiasing: true
        readonly property bool hoveredNow: wbArea.containsMouse && wbArea.enabled
        readonly property bool pressedNow: wbArea.pressed && hoveredNow && usable
        color: !usable ? (selected ? Theme.selectionTint : "transparent")
            : selected ? (pressedNow ? Theme.selectionTintPressed
                       : (hoveredNow ? Theme.selectionTintHover : Theme.selectionTint))
            : (pressedNow ? Theme.surfaceActive : (hoveredNow ? Theme.surfaceHover : "transparent"))
        border.width: selected ? 1.5 : 0
        border.color: selected ? Theme.accent : "transparent"
        opacity: usable ? 1 : (selected ? 0.62 : 0.40)
        scale: pressedNow ? 0.96 : 1.0
        Behavior on color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on border.color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on scale { NumberAnimation { duration: 100; easing.type: Easing.OutQuad } }

        Rectangle {
            anchors.centerIn: parent
            width: 16
            height: wb.logicalWidth
            radius: wb.logicalWidth / 2
            color: Theme.text
            antialiasing: true
        }
        MouseArea {
            id: wbArea
            anchors.fill: parent
            hoverEnabled: true
            enabled: wb.usable
            acceptedButtons: Qt.LeftButton
            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
            onEntered: wb.hovered(true, mapToItem(null, width / 2, 0).x)
            onExited: wb.hovered(false, 0)
            onPressed: wb.hovered(false, 0)
            onClicked: wb.clicked()
        }
    }

    component IconActionButton: Rectangle {
        id: ib
        property string iconSource: ""
        property bool usable: true
        property bool danger: false
        property bool busy: false
        property color spinnerColor: Theme.text
        signal clicked()
        signal hovered(bool on, real sceneX)

        width: 36
        height: 36
        radius: 8
        antialiasing: true
        readonly property bool hoveredNow: ibArea.containsMouse && ibArea.enabled
        readonly property bool pressedNow: ibArea.pressed && hoveredNow && usable
        color: !usable ? "transparent"
            : danger ? (pressedNow ? Theme.dangerPressed : (hoveredNow ? Theme.dangerHover : "transparent"))
            : (pressedNow ? Theme.surfaceActive : (hoveredNow ? Theme.surfaceHover : "transparent"))
        border.width: danger && usable && (pressedNow || hoveredNow) ? 1 : 0
        border.color: danger && usable ? (pressedNow ? Theme.error : Theme.dangerBorder) : "transparent"
        opacity: usable ? 1 : 0.40
        scale: pressedNow ? 0.96 : 1.0
        readonly property color fg: busy ? spinnerColor
            : !usable ? (danger ? Theme.textSecondary : Theme.textMuted)
            : (danger ? (hoveredNow || pressedNow ? Theme.error : Theme.textSecondary) : Theme.text)
        Behavior on color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on border.color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on scale { NumberAnimation { duration: 100; easing.type: Easing.OutQuad } }

        Icon {
            visible: !ib.busy
            anchors.centerIn: parent
            source: ib.iconSource
            color: ib.fg
            size: 18
        }
        Spinner {
            visible: ib.busy
            anchors.centerIn: parent
            size: 18
            color: ib.fg
            running: ib.busy
        }
        MouseArea {
            id: ibArea
            anchors.fill: parent
            hoverEnabled: true
            enabled: ib.usable
            acceptedButtons: Qt.LeftButton
            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
            onEntered: ib.hovered(true, mapToItem(null, width / 2, 0).x)
            onExited: ib.hovered(false, 0)
            onPressed: ib.hovered(false, 0)
            onClicked: ib.clicked()
        }
    }

    component ActionButton: Rectangle {
        id: ab
        property string label: ""
        property string iconSource: ""
        property bool primary: false
        property bool usable: true
        property bool busy: false
        signal clicked()
        signal hovered(bool on, real sceneX)

        width: 68
        height: 36
        radius: 8
        antialiasing: true
        readonly property bool hoveredNow: abArea.containsMouse && abArea.enabled
        readonly property bool pressedNow: abArea.pressed && hoveredNow && usable
        color: primary
            ? (pressedNow ? Theme.primaryPressed : (hoveredNow ? Theme.primaryHover : Theme.primary))
            : (pressedNow ? Theme.surfaceActive : (hoveredNow ? Theme.surfaceHover : Theme.surfaceElevated))
        border.width: primary && usable ? 0 : 1
        border.color: primary ? "transparent"
            : (pressedNow ? Theme.borderStrong : (hoveredNow ? Theme.border : Theme.borderSubtle))
        opacity: usable ? 1 : 0.42
        scale: pressedNow ? 0.96 : 1.0
        readonly property color fg: primary ? Theme.onPrimaryColor : Theme.text
        Behavior on color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on border.color { ColorAnimation { duration: Theme.animFast; easing.type: Easing.OutCubic } }
        Behavior on scale { NumberAnimation { duration: 100; easing.type: Easing.OutQuad } }

        Row {
            anchors.centerIn: parent
            spacing: 5
            Icon {
                visible: !ab.busy
                width: 16
                height: 16
                size: 16
                source: ab.iconSource
                color: ab.fg
            }
            Spinner {
                visible: ab.busy
                width: 16
                height: 16
                size: 16
                color: ab.fg
                running: ab.busy
            }
            Text {
                height: 18
                verticalAlignment: Text.AlignVCenter
                text: ab.label
                color: ab.fg
                font.family: Theme.fontFamilySans
                font.pixelSize: Theme.fontSizeNormal
                font.weight: ab.primary ? Font.DemiBold : Font.Medium
            }
        }
        MouseArea {
            id: abArea
            anchors.fill: parent
            hoverEnabled: true
            enabled: ab.usable
            acceptedButtons: Qt.LeftButton
            cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
            onEntered: ab.hovered(true, mapToItem(null, width / 2, 0).x)
            onExited: ab.hovered(false, 0)
            onPressed: ab.hovered(false, 0)
            onClicked: ab.clicked()
        }
    }

    // --- soft shadow layers ---------------------------------------------------
    Rectangle {
        anchors.fill: panel
        anchors.leftMargin: -8
        anchors.rightMargin: -8
        anchors.topMargin: -2
        anchors.bottomMargin: -12
        radius: 18
        color: Theme.shadowStrong
    }
    Rectangle {
        anchors.fill: panel
        anchors.leftMargin: -16
        anchors.rightMargin: -16
        anchors.topMargin: -4
        anchors.bottomMargin: -20
        radius: 26
        color: Theme.shadowSoft
    }

    // --- panel ----------------------------------------------------------------
    Rectangle {
        id: panel
        width: contentRow.implicitWidth + 20
        height: 48
        radius: 12
        antialiasing: true
        gradient: Gradient {
            GradientStop { position: 0.0; color: Theme.panelTop }
            GradientStop { position: 0.45; color: Theme.panelMiddle }
            GradientStop { position: 1.0; color: Theme.panelBottom }
        }
        border.width: 1
        border.color: Theme.panelBorder

        Rectangle {
            x: 14
            y: 1
            width: parent.width - 28
            height: 1
            color: Theme.topHighlight
        }

        // Swallow clicks/wheel on empty panel space so they never reach the stage.
        MouseArea {
            id: swallow
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            enabled: toolbarRoot.shown
            cursorShape: Qt.ArrowCursor
            onPressed: (mouse) => { mouse.accepted = true; }
            onWheel: (wheel) => { wheel.accepted = true; }
        }

        Row {
            id: contentRow
            anchors.centerIn: parent
            spacing: 6
            height: 36

            // --- tools --------------------------------------------------------
            Row {
                spacing: 4
                height: 36
                ToolButton {
                    id: cropButton
                    iconSource: "icons/crop.svg"
                    active: toolbarRoot.tool === "crop"
                    usable: toolbarRoot.interactive
                    onClicked: toolbarRoot.cropClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("crop", "裁剪选区", "C", sx);
                        else
                            toolbarRoot.clearTooltip("crop");
                    }
                }
                ToolButton {
                    id: penButton
                    iconSource: "icons/pen.svg"
                    active: toolbarRoot.tool === "pen"
                    usable: toolbarRoot.interactive
                    onClicked: toolbarRoot.penClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("pen", "画笔", "B", sx);
                        else
                            toolbarRoot.clearTooltip("pen");
                    }
                }
            }

            Item {
                width: 1
                height: 36
                Rectangle {
                    anchors.centerIn: parent
                    width: 1
                    height: 24
                    color: Theme.borderSubtle
                }
            }

            // --- pen options: swatches + widths --------------------------------
            Row {
                spacing: 8
                height: 36
                Item {
                    width: swatchRow.implicitWidth
                    height: 36
                    Row {
                        id: swatchRow
                        anchors.centerIn: parent
                        spacing: 2
                        Repeater {
                            model: toolbarRoot.swatches
                            delegate: Swatch {
                                id: swatchItem
                                required property var modelData
                                required property int index
                                swatchColor: modelData.hex
                                selected: toolbarRoot.strokeColor.toLowerCase()
                                    === modelData.hex.toLowerCase()
                                usable: toolbarRoot.interactive
                                onClicked: toolbarRoot.colorSelected(modelData.hex)
                                onHovered: (on, sx) => {
                                    var key = "sw" + index;
                                    if (on)
                                        toolbarRoot.requestTooltip(key, modelData.label,
                                            String(index + 1), sx);
                                    else
                                        toolbarRoot.clearTooltip(key);
                                }
                            }
                        }
                    }
                }
                Item {
                    width: widthRow.implicitWidth
                    height: 36
                    Row {
                        id: widthRow
                        anchors.centerIn: parent
                        spacing: 4
                        Repeater {
                            model: toolbarRoot.widthChoices
                            delegate: WidthButton {
                                required property int modelData
                                logicalWidth: modelData
                                selected: toolbarRoot.logicalWidth === modelData
                                usable: toolbarRoot.interactive
                                onClicked: toolbarRoot.widthSelected(modelData)
                                onHovered: (on, sx) => {
                                    var key = "w" + modelData;
                                    if (on)
                                        toolbarRoot.requestTooltip(key,
                                            "线宽 " + modelData + " px", "", sx);
                                    else
                                        toolbarRoot.clearTooltip(key);
                                }
                            }
                        }
                    }
                }
            }

            Item {
                width: 1
                height: 36
                Rectangle {
                    anchors.centerIn: parent
                    width: 1
                    height: 24
                    color: Theme.borderSubtle
                }
            }

            // --- history ------------------------------------------------------
            Row {
                spacing: 4
                height: 36
                IconActionButton {
                    iconSource: "icons/undo.svg"
                    usable: toolbarRoot.interactive && toolbarRoot.canUndo
                    onClicked: toolbarRoot.undoClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("undo", "撤销", "Ctrl Z", sx);
                        else
                            toolbarRoot.clearTooltip("undo");
                    }
                }
                IconActionButton {
                    iconSource: "icons/redo.svg"
                    usable: toolbarRoot.interactive && toolbarRoot.canRedo
                    onClicked: toolbarRoot.redoClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("redo", "重做", "Ctrl Shift Z", sx);
                        else
                            toolbarRoot.clearTooltip("redo");
                    }
                }
            }

            Item {
                width: 1
                height: 36
                Rectangle {
                    anchors.centerIn: parent
                    width: 1
                    height: 24
                    color: Theme.borderSubtle
                }
            }

            // --- actions ------------------------------------------------------
            Row {
                spacing: 6
                height: 36
                ActionButton {
                    label: "复制"
                    iconSource: "icons/copy.svg"
                    primary: true
                    usable: toolbarRoot.interactive
                    busy: toolbarRoot.busyAction === "copy"
                    onClicked: toolbarRoot.copyClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("copy", "复制到剪贴板", "Ctrl C", sx);
                        else
                            toolbarRoot.clearTooltip("copy");
                    }
                }
                ActionButton {
                    label: "保存"
                    iconSource: "icons/save.svg"
                    primary: false
                    usable: toolbarRoot.interactive
                    busy: toolbarRoot.busyAction === "save"
                    onClicked: toolbarRoot.saveClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("save", "保存到文件", "Ctrl S", sx);
                        else
                            toolbarRoot.clearTooltip("save");
                    }
                }
                IconActionButton {
                    iconSource: "icons/close.svg"
                    danger: true
                    usable: toolbarRoot.interactive
                    busy: toolbarRoot.busyAction === "cancel"
                    spinnerColor: Theme.error
                    onClicked: toolbarRoot.closeClicked()
                    onHovered: (on, sx) => {
                        if (on)
                            toolbarRoot.requestTooltip("close", "取消", "Esc", sx);
                        else
                            toolbarRoot.clearTooltip("close");
                    }
                }
            }
        }
    }

    // --- anchor tick (points at the selection center when clamped) -----------
    Rectangle {
        visible: toolbarRoot.tickVisible && toolbarRoot.shown
        z: 5
        x: toolbarRoot.tickX
        y: toolbarRoot.placement === "above" ? toolbarRoot.height - 2 : -1
        width: 32
        height: 3
        radius: 1.5
        antialiasing: true
        gradient: Gradient {
            orientation: Gradient.Horizontal
            GradientStop { position: 0.0; color: Theme.primary }
            GradientStop { position: 0.5; color: Theme.secondary }
            GradientStop { position: 1.0; color: Theme.accent }
        }
    }

    // --- tooltip --------------------------------------------------------------
    Item {
        id: tooltip
        z: 50
        visible: opacity > 0
        opacity: toolbarRoot.tooltipVisible ? 1 : 0
        width: tipRow.implicitWidth + 16
        height: 26
        x: {
            var lo = 12 - toolbarRoot.x;
            var hi = Math.max(lo, toolbarRoot.windowWidth - 12 - width - toolbarRoot.x);
            return Math.round(Math.max(lo, Math.min(toolbarRoot.tooltipAnchorX - toolbarRoot.x - width / 2, hi)));
        }
        y: {
            var above = -height - 8;
            var below = toolbarRoot.height + 8;
            var preferAbove = toolbarRoot.placement !== "above"
                && toolbarRoot.y + above >= 12;
            if (preferAbove)
                return above;
            if (toolbarRoot.y + below + height <= toolbarRoot.windowHeight - 12)
                return below;
            return above;
        }
        Behavior on opacity { NumberAnimation { duration: 120; easing.type: Easing.OutCubic } }

        Rectangle {
            anchors.fill: parent
            anchors.topMargin: 2
            radius: 10
            color: Theme.badgeShadow
        }
        Rectangle {
            anchors.fill: parent
            radius: 8
            color: Theme.tooltipFill
            border.width: 1
            border.color: Theme.border
        }
        Row {
            id: tipRow
            anchors.centerIn: parent
            spacing: 6
            Text {
                height: 18
                verticalAlignment: Text.AlignVCenter
                text: toolbarRoot.tooltipLabel
                color: Theme.text
                font.family: Theme.fontFamilySans
                font.pixelSize: Theme.fontSizeSmall
                font.weight: Font.Medium
            }
            Rectangle {
                visible: toolbarRoot.tooltipShortcut.length > 0
                width: tipShortcut.implicitWidth + 10
                height: 18
                radius: 4
                color: Theme.surfaceVariant
                border.width: 1
                border.color: Theme.borderSubtle
                Text {
                    id: tipShortcut
                    anchors.centerIn: parent
                    text: toolbarRoot.tooltipShortcut
                    color: Theme.tertiary
                    font.family: Theme.fontFamilyMono
                    font.pixelSize: 10
                }
            }
        }
    }
}
