#pragma once

#include <QtCore/QPointer>
#include <QtQml/qqmlregistration.h>
#include <QtQuick/QQuickItem>
#include <QtQuick/QQuickWindow>

// In a Scrim: keeps from the page what Qt's modal popup lets through.
// - A right click beside the popup. Qt 6.12 closes the popup for it, or, after a click that closed a
//   menu, neither closes the popup nor stops the click. It does nothing here.
// - A drag that starts in the popup: a DragHandler of the page takes it from the popup's control.
class ScrimGuard : public QQuickItem {
    Q_OBJECT
    QML_ELEMENT

public:
    using QQuickItem::QQuickItem;

    bool eventFilter(QObject *watched, QEvent *event) override;

protected:
    void itemChange(ItemChange change, const ItemChangeData &value) override;

private:
    bool takes(const QPointF &scenePosition) const;

    QPointer<QQuickWindow> m_window;
    bool m_rightHeld = false;
};
