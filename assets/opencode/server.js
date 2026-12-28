// Opens every session with what LAMS knows about the project. Written by `lams connect opencode`, which overwrites it.
import { spawn } from "node:child_process"

const COMMAND = [/* the command of `lams hook session-start` */]
// `lams` gives up earlier by itself.
const LIMIT = 5000
const SESSIONS = 200

const MISSING = "LAMS, the long-term memory of this project, did not answer. Go on without it, and tell the user once."

/** What `lams` says. When it fails, is late or is not there, the work goes on without the memory. */
function opening(sessionID, directory) {
  return new Promise((done) => {
    const [program, ...args] = COMMAND
    const lams = spawn(program, args, { cwd: directory, stdio: ["pipe", "pipe", "ignore"] })
    // Before anything that can throw: an error that nobody hears ends OpenCode.
    lams.on("error", () => end(MISSING))
    let said = ""
    const end = (text) => {
      clearTimeout(late)
      done(text)
    }
    const late = setTimeout(() => {
      lams.kill()
      lams.stdout?.destroy()
      end(MISSING)
    }, LIMIT)
    lams.stdout?.setEncoding("utf8")
    lams.stdout?.on("data", (part) => (said += part))
    lams.stdin?.on("error", () => {})
    lams.on("close", () => {
      try {
        end(JSON.parse(said).hookSpecificOutput.additionalContext)
      } catch {
        end(MISSING)
      }
    })
    lams.stdin?.end(JSON.stringify({ session_id: sessionID, cwd: directory, source: "startup" }))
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
