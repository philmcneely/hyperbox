import QtQuick
import Hyperbox.Ui

// The dimmer behind a modal overlay (.hb-scrim): T.Overlay.modal: Scrim {}
// The popup sets its opacity to 1 when it opens and to 0 when it closes; it fades in over
// duration-base (ease-standard) and out over duration-exit (ease-exit). At motion scale 0 both
// take duration-exit. No click, wheel, hover or drag reaches the page behind it.
// `instant`: it comes and goes at once, for a motion that draws its own dim.
Rectangle {
    id: root

    property bool instant: false

    color: Theme.scrim

    // A click in the popup that no control there keeps (a TapHandler only watches it) stops here.
    TapHandler {
        acceptedButtons: Qt.AllButtons
        gesturePolicy: TapHandler.ReleaseWithinBounds
    }
    ScrimGuard {}

    Behavior on opacity {
        id: fade
        enabled: !root.instant
        OpacityAnimator {
            duration: Theme.fade(fade.targetValue > 0 ? Theme.duration.base : Theme.duration.exit)
            easing.type: Easing.BezierSpline
            easing.bezierCurve: fade.targetValue > 0 ? Theme.easing.standard : Theme.easing.exit
        }
    }
}
