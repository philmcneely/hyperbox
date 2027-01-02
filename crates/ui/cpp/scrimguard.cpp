#include "scrimguard.h"

#include <QtGui/QContextMenuEvent>
#include <QtGui/QMouseEvent>

#include <algorithm>
#include <utility>

// The window's filter that came last runs first: before the filter of the popups' overlay.
void ScrimGuard::itemChange(ItemChange change, const ItemChangeData &value)
{
    if (change == ItemSceneChange) {
        if (m_window)
            m_window->removeEventFilter(this);
        m_window = value.window;
        if (m_window)
            m_window->installEventFilter(this);
    }
    QQuickItem::itemChange(change, value);
}

bool ScrimGuard::eventFilter(QObject *, QEvent *event)
{
    switch (event->type()) {
    case QEvent::MouseButtonPress:
    case QEvent::MouseButtonDblClick: {
        const auto *mouse = static_cast<QMouseEvent *>(event);
        if (mouse->button() != Qt::RightButton)
            return false;
        m_rightHeld = takes(mouse->scenePosition());
        return m_rightHeld;
    }
    case QEvent::MouseButtonRelease:
        return static_cast<QMouseEvent *>(event)->button() == Qt::RightButton
            && std::exchange(m_rightHeld, false);
    case QEvent::ContextMenu: {
        const auto *menu = static_cast<QContextMenuEvent *>(event);
        return menu->reason() == QContextMenuEvent::Mouse && takes(menu->pos());
    }
    case QEvent::MouseMove: {
        // Qt offers a move of a press that nothing took to each handler under the pointer.
        if (m_rightHeld)
            return true;
        // The page's handlers watch the press from the start and can take it at each move.
        auto *mouse = static_cast<QMouseEvent *>(event);
        const QQuickItem *overlay = parentItem() ? parentItem()->parentItem() : nullptr;
        const QEventPoint &point = mouse->point(0);
        for (const QPointer<QObject> &handler : mouse->passiveGrabbers(point)) {
            const auto *item = handler ? qobject_cast<QQuickItem *>(handler->parent()) : nullptr;
            if (overlay && item && !overlay->isAncestorOf(item))
                mouse->removePassiveGrabber(point, handler);
        }
        return false;
    }
    default:
        return false;
    }
}

// Whether the click is for the scrim: the pointer is on it, and no menu is open over its popup (such
// a click closes the menu).
bool ScrimGuard::takes(const QPointF &scenePosition) const
{
    QQuickItem *scrim = parentItem();
    const QQuickItem *overlay = scrim ? scrim->parentItem() : nullptr;
    if (!overlay)
        return false;
    const QPointF at = overlay->mapFromScene(scenePosition);
    if (overlay->childAt(at.x(), at.y()) != scrim)
        return false;
    // Qt puts the scrim right before its popup, and a popup that opens later at the end.
    const QList<QQuickItem *> items = overlay->childItems();
    return std::none_of(items.cbegin() + std::min(items.indexOf(scrim) + 2, items.size()), items.cend(), [](const QQuickItem *item) {
        constexpr int pressOutside = 0x01 | 0x02; // Popup.CloseOnPressOutside, CloseOnPressOutsideParent
        return item->isVisible() && item->parent() && item->parent()->property("closePolicy").toInt() & pressOutside;
    });
}
