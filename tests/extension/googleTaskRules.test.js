// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

// Run with: node --experimental-default-type=module --test tests/extension/googleTaskRules.test.js

import assert from 'node:assert/strict';
import {test} from 'node:test';

import {formatGoogleDueDate, googleTaskKey, isGoogleTaskVisible, parseGoogleDueDate} from '../../gnome-extension/src/googleTaskRules.js';

test('Google due dates stay date-only and reject invalid calendar dates', () => {
    assert.equal(parseGoogleDueDate('2026-12-10'), '2026-12-10');
    assert.equal(parseGoogleDueDate(''), null);
    assert.equal(parseGoogleDueDate('2026-02-30'), undefined);
    assert.equal(parseGoogleDueDate('2026-12-10T09:00:00Z'), undefined);
    assert.notEqual(formatGoogleDueDate('2026-12-10', 'en-CA'), '');
});

test('Google task visibility keeps completed opt-in and hidden tasks hidden', () => {
    const task = {account_id: 'a', task_list_id: 'list', id: '1'};
    assert.equal(isGoogleTaskVisible({...task, completed: false, hidden: false}, false), true);
    assert.equal(isGoogleTaskVisible({...task, completed: true, hidden: false}, false), false);
    assert.equal(isGoogleTaskVisible({...task, completed: false, hidden: true}, false), false);
    assert.equal(isGoogleTaskVisible({...task, completed: true, hidden: true}, true), false);
    assert.equal(isGoogleTaskVisible({...task, deleted: true}, true), false);
});

test('Google task keys include account and list identity', () => {
    const task = {account_id: 'a', task_list_id: 'list-a', id: 'same-id'};
    assert.notEqual(googleTaskKey(task), googleTaskKey({...task, account_id: 'b'}));
    assert.notEqual(googleTaskKey(task), googleTaskKey({...task, task_list_id: 'list-b'}));
});
