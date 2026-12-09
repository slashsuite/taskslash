/**
 * The launchd user agent that runs TaskSlash on macOS, as `install-service.ts` writes it to
 * `~/Library/LaunchAgents/<label>.plist`. launchd starts it at login and again whenever it exits
 * with a failure, and sends its stdout and stderr to one log file.
 */

/** The agent's label: its name to `launchctl` (`gui/<uid>/taskslash`) and its plist's file name. */
export const LABEL = "taskslash";

const escape = (text: string): string =>
  text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");

/** The plist that runs `<binary> daemon` under `LABEL`, logging to `log`. */
export function plist(binary: string, log: string): string {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>${LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>${escape(binary)}</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>${escape(log)}</string>
  <key>StandardErrorPath</key>
  <string>${escape(log)}</string>
</dict>
</plist>
`;
}
