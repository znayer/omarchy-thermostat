import QtQuick
import Quickshell.Io

// Runs `thermostat … --json`, one at a time, and hands back what it said.
Item {
  id: root

  required property string program
  readonly property bool busy: proc.running || settling
  property bool settling: false

  // `reply` is null when it failed, and `error` null when it worked.
  signal finished(var reply, var error)

  function run(args) {
    if (busy) return false
    settling = true
    proc.command = [program].concat(args, ["--json"])
    proc.running = true
    return true
  }

  function parse(text) {
    try { return JSON.parse(text) } catch (e) { return null }
  }

  function settle() {
    if (!settling) return
    settling = false
    var reply = parse(out.text)
    if (reply) return finished(reply, null)
    var failure = parse(err.text)
    finished(null, failure && failure.error ? failure.error : { code: "no_answer", message: "" })
  }

  Process {
    id: proc
    stdout: StdioCollector { id: out }
    stderr: StdioCollector { id: err }
    // Also how a program that couldn't be started shows itself.
    onRunningChanged: if (!running) Qt.callLater(root.settle)
  }
}
