import QtQuick
import QtQuick.Layouts
import Hyperbox.Ui

// The composer's signature (artboard Signatures, "compose"): one block under the person's text,
// drawn as the mail will look in this theme; it is not text in the editor. Hover or keyboard
// focus shows a ring and a small bar: "Edit signature" (the signature window for this From
// address) and Remove (from this message only; the flow offers Undo). A click selects it (the ring),
// and the text has the focus. Backspace or Delete removes it, selected or with the keyboard focus.
//     ComposeSignature { stored: JSON.stringify(state.signature.stored); onEditClicked: …; onRemoveClicked: … }
Item {
    id: root

    // The stored signature as JSON (either form).
    property string stored
    readonly property bool dark: Theme.surface.hslLightness < 0.5
    // The editor has the block selected (the form sets it): the ring shows.
    property bool selected: false
    readonly property bool focusInside: activeFocus || editButton.activeFocus || removeButton.activeFocus
    readonly property bool barShown: hover.hovered || focusInside
    // For tests.
    readonly property alias preview: preview
    readonly property alias editButton: editButton
    readonly property alias removeButton: removeButton

    signal clicked()
    signal editClicked()
    signal removeClicked()

    implicitWidth: 572
    implicitHeight: preview.implicitHeight + 16
    activeFocusOnTab: true
    Accessible.role: Accessible.Grouping
    Accessible.name: qsTr("Signature")

    HoverHandler { id: hover }
    TapHandler { onTapped: root.clicked() }

    function removes(event) {
        return (event.key === Qt.Key_Backspace || event.key === Qt.Key_Delete)
            && (event.modifiers & ~Qt.KeypadModifier) === Qt.NoModifier
    }
    Keys.onPressed: event => {
        event.accepted = removes(event)
        if (event.accepted) removeClicked()
    }

    // .sb-csig:hover: an inset 1 px ring in line-strong.
    Rectangle {
        anchors.fill: parent
        radius: Theme.radiusMd
        color: "transparent"
        border.width: 1
        border.color: root.barShown || root.selected ? Theme.lineStrong : "transparent"
        Behavior on border.color { ColorAnimation { duration: Theme.duration.fast * Theme.motionScale; easing.type: Easing.BezierSpline; easing.bezierCurve: Theme.easing.standard } }
    }

    SignaturePreview {
        id: preview
        x: 8; y: 8
        width: root.width - 16
        stored: root.stored
        dark: root.dark
    }

    // .sb-csig__bar: top 6, right 6, padding 2, gap 2, raised, a popover shadow.
    Surface {
        id: bar
        objectName: "signatureBar"
        anchors { top: parent.top; right: parent.right; margins: 6 }
        width: barRow.implicitWidth + 4
        height: barRow.implicitHeight + 4
        level: Theme.shadow.popover
        radius: Theme.radiusMd
        color: Theme.surfaceRaised
        opacity: root.barShown ? 1 : 0
        visible: opacity > 0
        Behavior on opacity { NumberAnimation { duration: Theme.duration.fast * Theme.motionScale; easing.type: Easing.BezierSpline; easing.bezierCurve: Theme.easing.standard } }
        RowLayout {
            id: barRow
            x: 2; y: 2
            spacing: 2
            Button {
                id: editButton
                objectName: "signatureEdit"
                size: "sm"
                variant: "ghost"
                onCard: true
                icon.name: "pencil"
                text: qsTr("Edit signature")
                onClicked: root.editClicked()
            }
            IconButton {
                id: removeButton
                objectName: "signatureRemove"
                size: "sm"
                onCard: true
                icon.name: "x"
                text: qsTr("Remove from this message")
                onClicked: root.removeClicked()
            }
        }
    }
}
