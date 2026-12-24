import QtQuick
import Quickshell
import qs.Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "znayer.thermostat"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  property bool demo: setting("demo", false) === true
  property bool showTemperature: setting("showTemperature", false) === true
  readonly property string program: Quickshell.env("HOME") + "/.local/bin/thermostat"
  readonly property int refreshMs: Math.max(1, Math.min(60, Number(setting("refreshMinutes", 5)) || 5)) * 60000

  // There is one widget per monitor. The first reads for all of them, and each
  // of these is set on all of them, so they never disagree.
  property var thermostats: []
  property string chosenId: ""
  property var error: null
  property double readAt: 0
  // What the user asked for and a thermostat hasn't confirmed, by its id: mode,
  // eco, temps ([one] or [heat, cool]) and fan.
  property var drafts: ({})

  property bool popupOpen: false
  property int edits: 0

  readonly property var current: pickCurrent()
  // `current` with the draft laid over it.
  readonly property var shown: overlay(current, draftOf(current))
  readonly property bool pending: Object.keys(drafts).length > 0
  readonly property bool connected: current !== null && !(error && error.code === "signed_out")
  readonly property string errorText: !error || error.code === "signed_out" ? ""
    : error.code === "no_answer" ? words.t("noAnswer") : String(error.message || "").slice(0, 300)

  function close() { popupOpen = false }

  function peers() {
    var all = bar && typeof bar.moduleWidgets === "function" ? bar.moduleWidgets(moduleName) : []
    // One that is being loaded or replaced isn't a widget yet.
    all = all.filter(function(w) { return w && "thermostats" in w })
    return all.length ? all : [root]
  }

  function publish(values) {
    var all = peers()
    for (var i = 0; i < all.length; i++)
      for (var key in values) all[i][key] = values[key]
  }

  function pickCurrent() {
    var first = String(setting("thermostat", "")).toLowerCase()
    var named = null
    for (var i = 0; i < thermostats.length; i++) {
      if (thermostats[i].id === chosenId) return thermostats[i]
      if (!named && String(thermostats[i].name).toLowerCase() === first) named = thermostats[i]
    }
    return named || thermostats[0] || null
  }

  // What's running isn't known right after a change, until the equipment
  // responds. Heat doesn't outlast a switch to Cool, though.
  function stillRunning(before, t) {
    var fits = !t.eco && (t.mode === "auto"
      || (before === "heating" && t.mode === "heat") || (before === "cooling" && t.mode === "cool"))
    return fits ? before : "idle"
  }

  function draftOf(t) { return t && drafts[t.id] || {} }

  // `drafts` with one thermostat's replaced, or dropped if there's nothing in it.
  function withDraft(id, draft) {
    var next = Object.assign({}, drafts)
    if (Object.keys(draft).length) next[id] = draft
    else delete next[id]
    return next
  }

  function overlay(t, d) {
    if (!t) return null
    var s = Object.assign({}, t)
    if (d.mode !== undefined) { s.mode = d.mode; s.target = null }
    if (d.eco !== undefined) { s.eco = d.eco; s.target = null }
    s.running = stillRunning(t.running, s)
    if (d.temps && s.target) {
      s.target = d.temps.length === 2 ? { heat: d.temps[0], cool: d.temps[1] }
        : s.mode === "cool" ? { cool: d.temps[0] } : { heat: d.temps[0] }
    }
    if (d.fan !== undefined && s.fan) s.fan = { on: d.fan !== "off", ends_at: null }
    return s
  }

  // ---------------------------------------------------------------- reading

  function refresh() {
    if (pending || changer.busy || reader.busy) return
    reader.edits = edits
    reader.run((demo ? ["--demo"] : []).concat("status"))
  }

  Command {
    id: reader
    property int edits: 0
    program: root.program
    onFinished: function(reply, error) {
      // Asked before a change, so it may not show it.
      if (edits !== root.edits) return
      if (reply && Array.isArray(reply.thermostats))
        root.publish({ thermostats: reply.thermostats.slice(0, 20), readAt: Date.now(), error: null })
      else
        root.publish({ error: error || { code: "no_answer", message: "" } })
    }
  }

  Timer {
    interval: root.refreshMs
    running: true
    repeat: true
    onTriggered: if (root.peers()[0] === root) root.refresh()
  }

  // Once every monitor's widget has joined the bar.
  Timer {
    interval: 300
    running: true
    onTriggered: {
      var first = root.peers()[0]
      if (first === root) return root.refresh()
      root.thermostats = first.thermostats
      root.chosenId = first.chosenId
      root.readAt = first.readAt
      root.error = first.error
    }
  }

  onDemoChanged: {
    publish({ thermostats: [], error: null, drafts: {} })
    Qt.callLater(refresh)
  }

  onPopupOpenChanged: if (popupOpen && Date.now() - readAt > 30000) refresh()

  // --------------------------------------------------------------- changing

  function choose(id) { publish({ chosenId: id }) }

  function want(kind, value) {
    if (!current) return
    var next = Object.assign({}, draftOf(current))
    next[kind] = value
    // A target belongs to the mode it was set in.
    if (kind === "mode" || kind === "eco") delete next.temps
    edits++
    publish({ drafts: withDraft(current.id, next), error: null })
    sendTimer.interval = kind === "temps" ? 1500 : 500
    sendTimer.restart()
  }

  // What the thermostat accepts, in its own unit.
  readonly property var limits: current && current.unit === "C"
    ? { low: 10, high: 32, step: 0.5, gap: 1.5 } : { low: 50, high: 89, step: 1, gap: 3 }

  function step(which, count) {
    if (shown && shown.target) setTarget(which, shown.target[which] + count * limits.step)
  }

  // Moves the heat or cool target, in Auto pushing the other along to keep the
  // gap the thermostat needs.
  function setTarget(which, value) {
    if (!shown || !shown.target || shown.target[which] === undefined) return
    var l = limits
    var snap = function(v) { return Math.round(v / l.step) * l.step }
    var clamp = function(v, low, high) { return Math.max(low, Math.min(high, snap(v))) }
    var heat = shown.target.heat, cool = shown.target.cool
    var next
    if (heat === undefined || cool === undefined) {
      next = [clamp(value, l.low, l.high)]
    } else if (which === "heat") {
      heat = clamp(value, l.low, l.high - l.gap)
      next = [heat, Math.max(snap(cool), heat + l.gap)]
    } else {
      cool = clamp(value, l.low + l.gap, l.high)
      next = [Math.min(snap(heat), cool - l.gap), cool]
    }
    // Dragging within a degree is not a change.
    if (JSON.stringify(next) !== JSON.stringify(draftOf(current).temps)) want("temps", next)
  }

  function send() {
    if (changer.busy || !pending) return
    var id = Object.keys(drafts)[0], draft = drafts[id]
    var kind = ["mode", "eco", "temps", "fan"].filter(function(k) { return draft[k] !== undefined })[0]
    var value = draft[kind]
    var t = thermostats.filter(function(t) { return t.id === id })[0]
    // No longer on the account.
    if (!t) return publish({ drafts: withDraft(id, {}) })
    var args = kind === "temps" ? ["set"].concat(value.map(function(v) { return v + t.unit }))
      : kind === "eco" ? ["eco", value ? "on" : "off"] : [kind, value]
    changer.thermostatId = id
    changer.kind = kind
    changer.value = value
    changer.run((demo ? ["--demo"] : []).concat(args, ["--thermostat=" + id]))
  }

  // Google allows only a few changes a minute, so wait for the last click. A new
  // mode waits less, as its target only shows once it is made.
  Timer {
    id: sendTimer
    onTriggered: root.send()
  }

  Command {
    id: changer
    property string thermostatId: ""
    property string kind: ""
    property var value: null
    program: root.program
    onFinished: function(reply, error) {
      if (!reply || !reply.thermostat) {
        root.publish({ drafts: root.withDraft(thermostatId, {}), error: error || { code: "no_answer", message: "" } })
        if (root.pending && !sendTimer.running) sendTimer.restart()
        return
      }
      var next = Object.assign({}, root.drafts[thermostatId])
      // Unless they've changed their mind since.
      if (next[kind] === value) delete next[kind]
      var changed = reply.thermostat
      root.publish({
        drafts: root.withDraft(thermostatId, next),
        thermostats: root.thermostats.map(function(t) {
          return t.id === changed.id ? Object.assign({ running: root.stillRunning(t.running, changed) }, changed) : t
        })
      })
      if (root.pending) { if (!sendTimer.running) root.send() }
      else settleTimer.restart()
    }
  }

  // The equipment takes a moment to respond to a change.
  Timer {
    id: settleTimer
    interval: 15000
    onTriggered: root.refresh()
  }

  // Saved in shell.json, which also brings the other monitors along.
  function toggleTemperature() {
    Quickshell.execDetached(["omarchy", "bar", "set", moduleName, "showTemperature", String(!showTemperature), "--json"])
  }

  function connectNest() {
    close()
    Quickshell.execDetached(["omarchy-launch-floating-terminal-with-presentation", program + " login"])
  }

  // ---------------------------------------------------------------- drawing

  function degrees(value) {
    return I18n.formatNumber(value, current && current.unit === "C" && value % 1 !== 0 ? 1 : 0)
  }

  // Whether any thermostat is heating or cooling, the one shown first.
  readonly property string running: {
    var all = [shown].concat(thermostats.map(function(t) { return overlay(t, draftOf(t)) }))
    for (var i = 0; i < all.length; i++)
      if (all[i] && all[i].online && (all[i].running === "heating" || all[i].running === "cooling")) return all[i].running
    return "idle"
  }

  readonly property string icon: !connected || !shown ? "󱔱"
    : running === "heating" ? "󰈸"
    : running === "cooling" ? "󰜗"
    : shown.eco ? "󰌪" : "󰔏"

  Translations { id: words; directory: Qt.resolvedUrl("i18n") }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.connected && root.showTemperature ? root.icon + (root.vertical ? "\n" : " ") + root.degrees(root.current.temperature) + "°" : root.icon
    dimmed: !root.connected || !root.current.online || root.error !== null
    tooltipText: !root.connected ? words.t("tooltip.disconnected")
      : root.error ? words.t("tooltip.stale")
      : words.t("tooltip.reading").arg(String(root.current.name).replace(/[<>&]/g, "")).arg(root.degrees(root.current.temperature))
    onPressed: function(mouseButton) {
      if (mouseButton === Qt.LeftButton) root.popupOpen = !root.popupOpen
      else if (mouseButton === Qt.RightButton) root.toggleTemperature()
    }
  }

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    contentWidth: popup.fittedContentWidth(Style.space(252))
    contentHeight: popup.fittedContentHeight(card.implicitHeight)

    Card {
      id: card
      width: parent.width
      widget: root
      strings: words
    }
  }
}
