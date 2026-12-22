// Level-2 Qt repro: one QWidget that paints a filled rect and a line of text
// through QPainter (raster backing store -> GDI flush), then quits on its own.
//
// Expected on WIE: a window with a blue band and "WIE widgets ok" in black on
// white, and "paint ok" printed once the first paint ran.
#include <QApplication>
#include <QPainter>
#include <QStyle>
#include <QTimer>
#include <QWidget>
#include <cstdio>

class Canvas : public QWidget {
public:
    bool painted = false;

protected:
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.fillRect(rect(), Qt::white);
        p.fillRect(QRect(0, 0, width(), 60), QColor(0x20, 0x60, 0xd0));
        p.setPen(Qt::black);
        p.drawText(QRect(0, 70, width(), 40), Qt::AlignCenter, "WIE widgets ok");
        if (!painted) {
            painted = true;
            std::printf("paint ok %dx%d\n", width(), height());
            std::fflush(stdout);
        }
    }
};

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    std::printf("qt %s style=%s\n", qVersion(),
                QApplication::style() ? qPrintable(QApplication::style()->name()) : "none");
    std::fflush(stdout);
    Canvas w;
    w.resize(400, 200);
    w.setWindowTitle("widgets_hello");
    w.show();
    // WIE_QT_KEEP=1 keeps the window open for a look; otherwise quit so the
    // app works as a scripted test.
    if (qgetenv("WIE_QT_KEEP").isEmpty())
        QTimer::singleShot(3000, &app, &QApplication::quit);
    const int rc = app.exec();
    std::printf("exit painted=%d\n", w.painted ? 1 : 0);
    return w.painted ? rc : 2;
}
