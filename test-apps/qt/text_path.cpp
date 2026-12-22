// Level-2 Qt repro: glyph outlines. QPainterPath::addText makes Qt's
// DirectWrite engine call IDWriteFontFace::GetGlyphRunOutline, which hands the
// glyph contours to a guest-side geometry sink (Qt's own COM object).
//
// Expected on WIE: "outline elements N bounds ..." with non-empty bounds, then a
// window with "PATH" filled in black at 64 px. Exit code 3 if the outline came
// back empty (a failed GetGlyphRunOutline still leaves one moveTo element).
#include <QApplication>
#include <QPainter>
#include <QPainterPath>
#include <QTimer>
#include <QWidget>
#include <cstdio>

static QPainterPath textOutline()
{
    QFont font;
    font.setPixelSize(64);
    QPainterPath path;
    path.addText(20, 120, font, "PATH");
    return path;
}

class Canvas : public QWidget {
public:
    QPainterPath outline = textOutline();
    bool painted = false;

protected:
    void paintEvent(QPaintEvent *) override
    {
        QPainter p(this);
        p.fillRect(rect(), Qt::white);
        p.setRenderHint(QPainter::Antialiasing);
        p.fillPath(outline, Qt::black);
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
    Canvas w;
    const int elements = w.outline.elementCount();
    const QRectF box = w.outline.boundingRect();
    std::printf("outline elements %d bounds %.0f,%.0f %.0fx%.0f\n", elements, box.x(), box.y(),
                box.width(), box.height());
    std::fflush(stdout);
    w.resize(400, 200);
    w.setWindowTitle("text_path");
    w.show();
    if (qgetenv("WIE_QT_KEEP").isEmpty())
        QTimer::singleShot(3000, &app, &QApplication::quit);
    const int rc = app.exec();
    std::printf("exit painted=%d\n", w.painted ? 1 : 0);
    if (box.isEmpty())
        return 3;
    return w.painted ? rc : 2;
}
