// Opens every session with what LAMS knows about the project. Written by `lams connect opencode`, which overwrites it.
import { spawn } from "node:child_process"

const COMMAND = [/* the command of `lams hook session-start` */]
// `lams` gives up earlier by itself.
const LIMIT = 5000
const SESSIONS = 200

/** What `lams` says, or nothing when it fails, is late or is not there: the work goes on without the memory. */
function opening(sessionID, directory) {
  return new Promise((done) => {
    const [program, ...args] = COMMAND
    const lams = spawn(program, args, { cwd: directory, stdio: ["pipe", "pipe", "ignore"] })
    let said = ""
    const end = (text) => {
      clearTimeout(late)
      done(text)
    }
    const late = setTimeout(() => {
      lams.kill()
      lams.stdout.destroy()
      end("")
    }, LIMIT)
    lams.stdout.setEncoding("utf8")
    lams.stdout.on("data", (part) => (said += part))
    lams.stdin.on("error", () => {})
    lams.on("error", () => end(""))
    lams.on("close", () => {
      try {
        end(JSON.parse(said).hookSpecificOutput.additionalContext)
      } catch {
        end("")
      }
    })
    lams.stdin.end(JSON.stringify({ session_id: sessionID, cwd: directory, source: "startup" }))
  })
}

export default {
  id: "lams",
  async setup(ctx) {
    const directory = ctx.location.directory
    // Asked once for each session: the same text in every request keeps the provider's cache.
    const opened = new Map()
    await ctx.session.hook("context", async (request) => {
      try {
        const id = request.sessionID
        if (!opened.has(id)) {
          if (opened.size >= SESSIONS) opened.delete(opened.keys().next().value)
          opened.set(id, opening(id, directory))
        }
        const text = await opened.get(id)
        if (text) request.system.push({ type: "text", text })
      } catch {
        // An error here would stop the request of the user.
      }
    })
  },
}
