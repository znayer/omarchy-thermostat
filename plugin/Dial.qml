import QtQuick
import QtQuick.Shapes
import qs.Commons
import qs.Commons as Commons

// A 270° ring of ticks, after Thermo's: lit from the room's temperature to the
// target, which can be dragged or scrolled.
Item {
  id: root

  required property var widget
  // The thermostat to show, and which target − and + move.
  property var t: null
  property string which: "heat"

  readonly property color heat: "#ff8a4c"
  readonly property color cool: "#5aa9ff"
  readonly property color eco: "#5fce8e"
  readonly property color ink: Commons.Color.foreground

  readonly property var limits: widget.limits
  readonly property var heatAt: t && t.target && t.target.heat !== undefined ? t.target.heat : null
  readonly property var coolAt: t && t.target && t.target.cool !== undefined ? t.target.cool : null
  readonly property bool movable: t !== null && t.online && !t.eco && t.target !== null
  readonly property color glow: !t || !t.online ? "transparent" : t.eco ? eco
    : t.running === "heating" ? heat : t.running === "cooling" ? cool : "transparent"

  signal picked(string which)

  function fraction(value) {
    return Math.max(0, Math.min(1, (value - limits.low) / (limits.high - limits.low)))
  }

  function tickColor(value) {
    var rest = Util.alpha(ink, 0.2)
    if (!t || !t.online || !t.target) return rest
    if (t.eco) return heatAt !== null && coolAt !== null && value >= heatAt && value <= coolAt ? eco : rest
    if (heatAt !== null && value >= t.temperature && value <= heatAt) return heat
    if (coolAt !== null && value <= t.temperature && value >= coolAt) return cool
    return rest
  }

  Shape {
    anchors.fill: parent
    preferredRendererType: Shape.CurveRenderer
    opacity: root.glow.a > 0 ? 0.22 : 0
    Behavior on opacity { NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic } }
    ShapePath {
      strokeWidth: -1
      fillGradient: RadialGradient {
        centerX: root.width / 2; centerY: root.height / 2; centerRadius: root.width / 2
        focalX: centerX; focalY: centerY
        GradientStop { position: 0; color: root.glow }
        GradientStop { position: 1; color: Util.alpha(root.glow, 0) }
      }
      PathAngleArc {
        centerX: root.width / 2; centerY: root.height / 2
        radiusX: root.width / 2; radiusY: root.width / 2
        startAngle: 0; sweepAngle: 360
      }
    }
  }

  // A mark on the ring, at a fraction of the way round it.
  component Mark: Item {
    id: mark
    property real at: 0
    property real thickness: 2
    property real reach: 0
    property color color: root.ink
    anchors.fill: parent
    rotation: -135 + at * 270
    Rectangle {
      anchors.horizontalCenter: parent.horizontalCenter
      y: Style.space(4) - mark.reach
      width: mark.thickness
      height: Style.space(12) + mark.reach * 2
      radius: width / 2
      color: mark.color
      antialiasing: true
    }
  }

  Repeater {
    model: 81
    Mark {
      required property int index
      at: index / 80
      thickness: Style.spaceReal(1.6)
      color: root.tickColor(root.limits.low + at * (root.limits.high - root.limits.low))
    }
  }

  Mark {
    visible: root.t !== null && root.t.online
    at: root.t ? root.fraction(root.t.temperature) : 0
    thickness: Style.spaceReal(2.5)
    reach: Style.spaceReal(1)
  }

  component Knob: Mark {
    property var value: null
    visible: root.movable && value !== null
    at: value !== null ? root.fraction(value) : 0
    thickness: Style.spaceReal(6)
    reach: Style.spaceReal(3)
  }
  Knob { value: root.heatAt; color: root.heat }
  Knob { value: root.coolAt; color: root.cool }

  MouseArea {
    anchors.fill: parent
    enabled: root.movable
    property bool dragging: false
    property real wheeled: 0

    function valueAt(mouse) {
      var angle = Math.atan2(mouse.x - width / 2, height / 2 - mouse.y) * 180 / Math.PI
      return root.limits.low + Math.max(0, Math.min(1, (angle + 135) / 270)) * (root.limits.high - root.limits.low)
    }

    // Only the ring is a handle, so a stray click inside changes nothing.
    onPressed: function(mouse) {
      dragging = Math.hypot(mouse.x - width / 2, mouse.y - height / 2) > width * 0.38
      if (!dragging) { mouse.accepted = false; return }
      var value = valueAt(mouse)
      if (root.heatAt !== null && root.coolAt !== null)
        root.picked(Math.abs(value - root.heatAt) <= Math.abs(value - root.coolAt) ? "heat" : "cool")
      root.widget.setTarget(root.which, value)
    }
    onPositionChanged: function(mouse) { if (dragging) root.widget.setTarget(root.which, valueAt(mouse)) }
    onReleased: dragging = false
    onWheel: function(wheel) {
      wheeled += wheel.angleDelta.y
      var steps = Math.trunc(wheeled / 120)
      if (steps === 0) return
      wheeled -= steps * 120
      root.widget.step(root.which, steps)
    }
  }
}
