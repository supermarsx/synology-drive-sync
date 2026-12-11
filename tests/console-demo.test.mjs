import assert from 'node:assert/strict';
import test from 'node:test';
import {makeTerminal} from '../docs/demo/terminal.mjs';

const fixture = {plan:'Plan: 3 uploads\nPlan only; no remote changes were made.',
  sync:'Sync complete: 3 uploaded',again:'Plan: 0 uploads\nAlready in sync; no remote changes were needed.'};

test('plans do not mutate the fixture; sync is idempotent and reset starts over', () => {
  const console = makeTerminal(fixture);
  assert.equal(console.run('synology-drive-sync plan --profile documents --exit-code').exit, 10);
  assert.equal(console.run('plan --profile documents').exit, 0);
  assert.equal(console.deposited, false);
  assert.match(console.run('synology-drive-sync sync --profile documents').text, /3 uploaded/);
  assert.match(console.run('sync --profile documents').text, /Already in sync/);
  assert.equal(console.run('plan --profile documents --exit-code').exit, 0);
  assert.equal(console.run('reset').clear, true);
  assert.equal(console.deposited, false);
});

test('shell operators and flags outside the demo allowlist do not execute or change state', () => {
  const console = makeTerminal(fixture);
  for (const command of ['sync --profile documents --delete', 'sync --profile documents; date',
    'synology-drive-sync doctor', 'sync --profile other', 'synology-drive-sync --version']) {
    assert.equal(console.run(command).exit, 2);
    assert.equal(console.deposited, false);
  }
});
