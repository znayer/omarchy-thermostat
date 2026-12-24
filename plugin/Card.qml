import QtQuick
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// What opens from the bar: the dial, and a row of icons for everything else.
Column {
  id: root

  required property var widget
  required property var strings

  readonly property var t: widget.shown
  readonly property bool auto: t !== null && t.mode === "auto" && !t.eco && t.target !== null
  // Which target − and + move in Auto.
  property string picked: "heat"
  readonly property string which: auto ? picked : t && t.mode === "cool" ? "cool" : "heat"
  readonly property color ink: Commons.Color.foreground
  readonly property color dim: Util.alpha(ink, 0.6)

  readonly property var modeIcons: ({ heat: "󰈸", cool: "󰜗", auto: "󰁪", off: "󰐥" })
  readonly property var modeColors: ({ heat: dial.heat, cool: dial.cool, auto: ink, off: ink })

  spacing: Style.space(10)

  component Label: Text {
    textFormat: Text.PlainText
    color: root.ink
    font.family: Style.font.family
    font.pixelSize: Style.font.bodySmall
  }

  component Icon: Button {
    property bool on: false
    property color tint: root.ink
    width: Style.space(32)
    height: Style.space(32)
    horizontalPadding: 0
    verticalPadding: 0
    foreground: on ? tint : root.dim
    background: on ? Util.alpha(tint, 0.18) : "transparent"
    iconSize: Style.font.iconLarge
  }

  Label {
    anchors.horizontalCenter: parent.horizontalCenter
    visible: root.widget.connected && root.widget.demo
    text: root.strings.t("demo")
    color: root.dim
  }

  Grid {
    id: tabs
    width: parent.width
    visible: root.widget.connected && root.widget.thermostats.length > 1
    columns: 2
    spacing: Style.space(4)

    Repeater {
      model: root.widget.thermostats
      Button {
        required property var modelData
        readonly property bool on: root.t !== null && root.t.id === modelData.id
        width: (tabs.width - tabs.spacing) / 2
        horizontalPadding: Style.space(4)
        text: modelData.name + " " + root.widget.degrees(modelData.temperature) + "°"
        fontSize: Style.font.bodySmall
        foreground: on ? root.ink : root.dim
        background: on ? Util.alpha(root.ink, 0.1) : "transparent"
        onClicked: root.widget.choose(modelData.id)
      }
    }
  }

  Item {
    anchors.horizontalCenter: parent.horizontalCenter
    visible: root.widget.connected
    width: Style.space(196)
    height: Style.space(190)

    Dial {
      id: dial
      width: parent.width
      height: width
      widget: root.widget
      t: root.t
      which: root.which
      onPicked: function(which) { root.picked = which }
    }

    component Degrees: Label {
      property string name: ""
      property var value: null
      visible: value !== undefined && value !== null
      text: visible ? root.widget.degrees(value) + "°" : ""
      font.pixelSize: Math.round(Style.font.displayLarge * (root.auto || (root.t && root.t.eco) ? 1.15 : 1.9))
      font.weight: Font.Light
      // Centers the figures, not the degree sign with them.
      leftPadding: root.auto || (root.t && root.t.eco) ? 0 : font.pixelSize * 0.35
      opacity: root.auto && root.which !== name ? 0.45 : 1
      MouseArea {
        anchors.fill: parent
        enabled: root.auto
        cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
        onClicked: root.picked = parent.name
      }
    }

    Column {
      anchors.horizontalCenter: dial.horizontalCenter
      anchors.verticalCenter: dial.verticalCenter
      anchors.verticalCenterOffset: -Style.space(4)
      spacing: Style.space(2)

      Row {
        anchors.horizontalCenter: parent.horizontalCenter
        spacing: Style.space(10)
        Degrees { name: "heat"; value: root.t && root.t.target ? root.t.target.heat : null }
        Degrees { name: "cool"; value: root.t && root.t.target ? root.t.target.cool : null }
        Label {
          visible: root.t !== null && root.t.target === null
          text: root.t && root.t.mode === "off" ? root.strings.t("off") : "…"
          font.pixelSize: Math.round(Style.font.displayLarge * 1.5)
          font.weight: Font.Light
        }
      }
      Label {
        anchors.horizontalCenter: parent.horizontalCenter
        // With several, it's beside each name.
        visible: !tabs.visible || (root.t !== null && !root.t.online)
        text: !root.t ? "" : !root.t.online ? root.strings.t("offline")
          : root.strings.t("inside").arg(root.widget.degrees(root.t.temperature))
        color: root.dim
      }
    }

    // In the gap at the bottom of the ring.
    Row {
      anchors.horizontalCenter: parent.horizontalCenter
      anchors.bottom: parent.bottom
      spacing: Style.space(10)
      visible: dial.movable
      Icon { iconText: "󰍴"; radius: width / 2; background: Util.alpha(root.ink, 0.08); foreground: root.ink; onClicked: root.widget.step(root.which, -1) }
      Icon { iconText: "󰐕"; radius: width / 2; background: Util.alpha(root.ink, 0.08); foreground: root.ink; onClicked: root.widget.step(root.which, 1) }
    }
  }

  Row {
    anchors.horizontalCenter: parent.horizontalCenter
    visible: root.widget.connected && root.t !== null && root.t.online
    spacing: Style.space(4)

    Repeater {
      model: root.t ? root.t.modes : []
      Icon {
        required property string modelData
        iconText: root.modeIcons[modelData] || ""
        tooltipText: root.strings.t("mode." + modelData)
        on: root.t !== null && root.t.mode === modelData
        tint: root.modeColors[modelData] || root.ink
        onClicked: if (!on) root.widget.want("mode", modelData)
      }
    }
    Icon {
      iconText: "󰌪"
      tooltipText: root.strings.t("eco")
      on: root.t !== null && root.t.eco
      tint: dial.eco
      onClicked: root.widget.want("eco", !on)
    }
    Icon {
      visible: root.t !== null && root.t.fan !== null
      iconText: "󰈐"
      tooltipText: root.strings.t(on ? "fanOn" : "fan")
      on: root.t !== null && root.t.fan !== null && root.t.fan.on
      onClicked: root.widget.want("fan", on ? "off" : "30m")
    }
  }

  Label {
    visible: root.widget.errorText !== ""
    width: parent.width
    horizontalAlignment: Text.AlignHCenter
    text: root.widget.errorText
    color: root.dim
    wrapMode: Text.Wrap
  }

  Button {
    anchors.horizontalCenter: parent.horizontalCenter
    visible: root.widget.error !== null && root.widget.error.code === "signed_out"
    text: root.strings.t("connect")
    bordered: true
    onClicked: root.widget.connectNest()
  }
}
