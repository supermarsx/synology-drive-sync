/** Browser-local state machine. Nothing in this module evaluates shell text. */
const root = String.raw`(?:synology-drive-sync\s+)?`;
const plan = new RegExp(`^${root}plan\\s+--profile\\s+documents(?:\\s+(--exit-code))?$`);
const sync = new RegExp(`^${root}sync\\s+--profile\\s+documents$`);

export function makeTerminal(recordings) {
  let deposited = false;
  return {
    get deposited() { return deposited; },
    run(raw) {
      const command = String(raw).trim();
      if (command === 'reset') { deposited = false; return { clear: true, text: 'Sandbox reset. Three uploads are pending again.' }; }
      if (command === 'clear') return { clear: true, text: '' };
      if (command === 'help' || command === '--help') return { text: 'Demo commands: plan --profile documents, sync --profile documents, plan --profile documents --exit-code, clear, reset.' };
      const planned = plan.exec(command);
      if (planned) return {
        text: deposited ? recordings.again.replace(/Already in sync;.*$/m,'Plan only; no remote changes were made.') : recordings.plan,
        exit: !deposited && planned[1] ? 10 : 0,
      };
      if (sync.test(command)) {
        const text = deposited ? recordings.again : recordings.sync;
        deposited = true;
        return { text, exit: 0 };
      }
      return { text: 'This demo only accepts the commands listed in help. No command was executed.', exit: 2 };
    },
  };
}
