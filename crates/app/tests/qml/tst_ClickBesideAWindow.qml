import QtQuick
import QtQuick.Templates as T
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"

// Run by crates/app/tests/qml.rs. While a window with a scrim is open, the page behind it gets no
// click, double click, drag, wheel or hover. Beside the window a right click does nothing and a left
// click closes it, where that window closes so. Each is checked after the click on a menu item too:
// Qt then let the next right click through to the page.
Item {
    id: test
    width: 1200
    height: 900
    readonly property bool busy: driver.busy
    property var got: []
    property bool chosen: false
    function log(what) { got = got.concat(what) }
    TestEvent { id: events }

    // The page: its left part takes input with handlers, its right part with a MouseArea.
    TapHandler { onTapped: test.log("left click"); onDoubleTapped: test.log("double click") }
    TapHandler { acceptedButtons: Qt.RightButton; onTapped: test.log("right click") }
    TapHandler { acceptedButtons: Qt.MiddleButton; onTapped: test.log("middle click") }
    DragHandler { target: null; acceptedButtons: Qt.LeftButton | Qt.RightButton; onActiveChanged: if (active) test.log("drag") }
    PointHandler { acceptedButtons: Qt.AllButtons; onActiveChanged: if (active) test.log("press") }
    HoverHandler { onPointChanged: if (hovered) test.log("hover") }
    WheelHandler { onWheel: test.log("wheel") }
    MouseArea {
        anchors { fill: parent; leftMargin: 600 }
        acceptedButtons: Qt.AllButtons
        hoverEnabled: true
        onPressed: test.log("press in the area")
        onPositionChanged: test.log("move in the area")
        onDoubleClicked: test.log("double click in the area")
        onWheel: test.log("wheel in the area")
    }

    Menu { id: menu; MenuItem { text: "Open"; onTriggered: test.chosen = true } }
    Dialog { id: dialog; title: "Delete it?"; body: "It goes."; confirmText: "Delete" }
    ShortcutSheet { id: shortcuts }
    CommandPalette { id: palette }
    ComposeSheet { id: compose }
    SignatureWindow { id: signature }
    AttachmentPreview { id: preview; files: [{ name: "plan.txt", size: 2100 }] }

    function check(ok, what) { if (!ok) driver.fail(what) }
    function quiet(what) { check(got.length === 0, "behind the window, " + what + ": " + got.join(", ")) }
    function find(item, match) {
        if (match(item)) return item
        for (const child of item.children) {
            const hit = find(child, match)
            if (hit) return hit
        }
        return null
    }
    function press(x, y, button) { events.mouseClick(test, x, y, button, Qt.NoModifier, -1) }
    function drag(x, y, button) {
        events.mousePress(test, x, y, button, Qt.NoModifier, -1)
        for (let i = 1; i < 6; ++i) events.mouseMove(test, x + 8 * i, y + 8 * i, -1, button, Qt.NoModifier)
        events.mouseRelease(test, x + 40, y + 40, button, Qt.NoModifier, -1)
    }
    function input(x, y, where) {
        press(x, y, Qt.RightButton)
        quiet("a right click " + where)
        events.mouseDoubleClickSequence(test, x, y, Qt.RightButton, Qt.NoModifier, -1)
        quiet("a right double click " + where)
        drag(x, y, Qt.RightButton)
        quiet("a right drag " + where)
        events.mouseWheel(test, x, y, Qt.NoButton, Qt.NoModifier, 0, 120, -1)
        quiet("the wheel " + where)
        events.mouseMove(test, x + 2, y + 2, -1, Qt.NoButton, Qt.NoModifier)
        quiet("the pointer " + where)
    }

    // The click on a menu item, which closes the menu.
    readonly property var menuClick: [
        { what: "a menu", then: () => { chosen = false; menu.popup(test, 500, 500) } },
        { what: "its item", until: () => menu.opened, then: () => events.mouseClick(menu.itemAt(0), 20, 10, Qt.LeftButton, Qt.NoModifier, -1) },
        { what: "the menu is gone", until: () => chosen && !menu.visible }
    ]
    // `closes`: a left click beside the window closes it.
    function steps(name, win, closes, before) {
        return [...before,
            { what: name, then: () => win.open() },
            { what: name + " opens", until: () => win.opened, then: () => {
                got = []
                for (const x of [8, 1190]) input(x, 500, "beside " + name)
                input(win.x + 5, win.y + win.height / 2, "in " + name)
                check(win.opened, "a right click leaves " + name + " open")
            } },
            { what: "a left click beside " + name, until: () => win.opened, then: () => press(8, 500, Qt.LeftButton) },
            { what: name + (closes ? " closes" : " stays"), until: () => closes ? !win.visible : win.opened, then: () => {
                check(!got.some(what => what !== "hover"), "behind the window, a left click: " + got.join(", "))
                win.close()
            } },
            { what: name + " is gone", until: () => !win.visible, then: () => { got = []; press(8, 500, Qt.RightButton) } },
            { what: "the page takes a right click again", until: () => got.includes("right click") }
        ]
    }
    function both(name, win, closes) { return [...steps(name, win, closes, []), ...steps(name + " after a menu", win, closes, menuClick)] }

    StepDriver {
        id: driver
        steps: [
            ...test.both("a dialog", dialog, true),
            ...test.both("the shortcut sheet", shortcuts, true),
            ...test.both("the palette", palette, true),
            ...test.both("a new message", compose, true),
            ...test.both("the signature window", signature, false),

            // The previewer fills the window, and draws its own dim.
            ...test.menuClick,
            { what: "a preview", then: () => preview.open() },
            { what: "it opens", until: () => preview.opened, then: () => {
                got = []
                for (const x of [8, 1190]) input(x, 500, "beside a file")
                check(preview.opened, "a right click leaves the file open")
                preview.close()
            } },

            { what: "a dialog with a control", until: () => !preview.visible, then: () => dialog.open() },
            { what: "a drag from its button", until: () => dialog.opened, then: () => {
                const at = find(dialog.contentItem, i => i.clicked !== undefined && i.text === "Cancel").mapToItem(test, 15, 5)
                got = []
                drag(at.x, at.y, Qt.LeftButton)
                quiet("a drag from a button")
                check(dialog.opened, "the dialog stays")
                menu.popup(test, 20, 20)
            } },
            // A right click beside a menu closes the menu only.
            { what: "a menu over the dialog", until: () => menu.opened, then: () => press(8, 500, Qt.RightButton) },
            { what: "the menu closes", until: () => !menu.visible, then: () => {
                check(dialog.opened, "the dialog under the menu stays")
                quiet("a right click beside a menu")
                events.keyClick(Qt.Key_Escape, Qt.NoModifier, -1)
            } },
            { what: "Escape closes the dialog", until: () => !dialog.visible }
        ]
    }
}
