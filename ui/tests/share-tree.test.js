import assert from 'node:assert/strict';
import { test } from 'node:test';
import { shareTree } from '../src/routes/share-tree.js';

test('matches disk hierarchy without mixing identical filenames across roots', () => {
  const one = { name: 'notes.txt', remote: '@@Nineveh-1\\Papers\\2026\\notes.txt' };
  const two = { name: 'notes.txt', remote: '@@Nineveh-1\\Papers\\notes.txt' };
  const three = { name: 'notes.txt', remote: '@@Nineveh-2\\notes.txt' };
  const [first, second, empty] = shareTree(['/archive', '/work', '/empty'], [one, two, three]);

  const papers = first.folders.get('Papers');
  assert.equal(first.name, '/archive');
  assert.deepEqual(papers.folders.get('2026').files, [one]);
  assert.deepEqual(papers.files, [two]);
  assert.equal(second.name, '/work');
  assert.deepEqual(second.files, [three]);
  assert.equal(empty.folders.size, 0);
  assert.deepEqual(empty.files, []);
});
