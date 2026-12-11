import {makeTerminal} from './terminal.mjs';
import recordings from './recordings.mjs';

const term = makeTerminal(recordings);
const output = document.querySelector('#output');
const field = document.querySelector('#command');
const form = document.querySelector('#command-form');
const remote = document.querySelector('#remote-count');
const outcome = document.querySelector('#outcome');
const history = [];
let cursor = 0;
function line(text, kind) {
  if (!text) return;
  const entry = document.createElement('pre');
  entry.className = kind;
  entry.textContent = text;
  output.append(entry);
}
function run(command) {
  if (!command.trim()) return;
  history.push(command); cursor = history.length;
  const result = term.run(command);
  if (result.clear) output.replaceChildren();
  else line('$ '+command,'prompt');
  line(result.text,'response');
  if (result.exit !== undefined) line('Exit '+result.exit,'exit');
  remote.textContent = term.deposited ? '5 of 5 files present' : '2 of 5 files present';
  outcome.textContent = term.deposited ? 'Destination is in sync' : 'Three uploads pending';
  field.value = '';
  output.scrollTop = output.scrollHeight;
}
line('The documents profile is ready. Start with Plan, then Sync twice to see what changes.','response');
form.addEventListener('submit', event => { event.preventDefault(); run(field.value); });
document.querySelectorAll('[data-command]').forEach(button => button.addEventListener('click',()=>run(button.dataset.command)));
field.addEventListener('keydown', event => {
  if(event.key!=='ArrowUp'&&event.key!=='ArrowDown')return;
  event.preventDefault();
  cursor = Math.max(0,Math.min(history.length,cursor+(event.key==='ArrowUp'?-1:1)));
  field.value = history[cursor] ?? '';
});
