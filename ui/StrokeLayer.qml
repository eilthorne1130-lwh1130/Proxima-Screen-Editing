import QtQuick

// Canvas renderer for pen strokes in image-pixel coordinates. Two instances
// are stacked by ImageStage: one for committed strokes, one for the live stroke.
// Path construction matches the backend (moveTo, midpoint quadratic smoothing
// for i in 1..len-2, lineTo last; len==2 line; len==1 round dot), with round
// caps/joins and clipping to the current crop rectangle.
Canvas {
    id: canvas

    property int imageWidth: 0
    property int imageHeight: 0
    property var crop: null
    property var strokes: []
    property var activeStroke: null
    property bool clipToCrop: true

    antialiasing: true

    function refresh() {
        requestPaint();
    }

    onImageWidthChanged: requestPaint()
    onImageHeightChanged: requestPaint()
    onCropChanged: requestPaint()
    onStrokesChanged: requestPaint()
    onActiveStrokeChanged: requestPaint()
    onWidthChanged: requestPaint()
    onHeightChanged: requestPaint()
    onAvailableChanged: if (available) requestPaint()
    Component.onCompleted: requestPaint()

    function drawStroke(ctx, s) {
        if (!s || typeof s.color !== "string" || !(s.width > 0))
            return;
        var pts = s.points;
        if (!pts || pts.length === 0)
            return;
        ctx.strokeStyle = s.color;
        ctx.fillStyle = s.color;
        ctx.lineWidth = s.width;
        if (pts.length === 1) {
            ctx.beginPath();
            ctx.arc(pts[0].x, pts[0].y, s.width / 2, 0, Math.PI * 2);
            ctx.fill();
            return;
        }
        ctx.beginPath();
        ctx.moveTo(pts[0].x, pts[0].y);
        if (pts.length === 2) {
            ctx.lineTo(pts[1].x, pts[1].y);
        } else {
            for (var i = 1; i < pts.length - 1; i++) {
                var p = pts[i];
                var q = pts[i + 1];
                ctx.quadraticCurveTo(p.x, p.y, (p.x + q.x) / 2, (p.y + q.y) / 2);
            }
            var last = pts[pts.length - 1];
            ctx.lineTo(last.x, last.y);
        }
        ctx.stroke();
    }

    onPaint: {
        var ctx = getContext("2d");
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.clearRect(0, 0, canvas.width, canvas.height);
        if (imageWidth <= 0 || imageHeight <= 0 || canvas.width <= 0 || canvas.height <= 0)
            return;
        var sx = canvas.width / imageWidth;
        var sy = canvas.height / imageHeight;
        ctx.save();
        ctx.setTransform(sx, 0, 0, sy, 0, 0);
        if (clipToCrop && crop && crop.w > 0 && crop.h > 0) {
            ctx.beginPath();
            ctx.rect(crop.x, crop.y, crop.w, crop.h);
            ctx.clip();
        }
        ctx.lineCap = "round";
        ctx.lineJoin = "round";
        var list = strokes || [];
        for (var i = 0; i < list.length; i++)
            drawStroke(ctx, list[i]);
        if (activeStroke)
            drawStroke(ctx, activeStroke);
        ctx.restore();
    }
}
