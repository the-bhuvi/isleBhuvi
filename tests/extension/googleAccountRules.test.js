// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

// Run with: node --experimental-default-type=module --test tests/extension/googleAccountRules.test.js

import assert from 'node:assert/strict';
import {test} from 'node:test';

import {activeGoogleAccount, selectedGoogleEvents, showGoogleConnectAction} from
    '../../gnome-extension/src/googleAccountRules.js';

test('active account selection never falls back to another connected identity', () => {
    const accounts = [
        {id: 'first', connected: true},
        {id: 'selected', connected: false},
    ];
    assert.equal(activeGoogleAccount(accounts, 'selected'), accounts[1]);
    assert.equal(activeGoogleAccount(accounts, 'missing'), null);
    assert.equal(activeGoogleAccount(accounts, null), null);
});

test('Google connection action remains visible until the active account connects', () => {
    assert.equal(showGoogleConnectAction(null, null), true);
    assert.equal(showGoogleConnectAction({connected: false}, null), true);
    assert.equal(showGoogleConnectAction({connected: true}, {state: 'pending'}), true);
    assert.equal(showGoogleConnectAction({connected: true}, null), false);
});

test('Calendar events include only selected calendars from the active account', () => {
    const calendars = [
        {account_id: 'active', id: 'primary', selected: true},
        {account_id: 'active', id: 'hidden', selected: false},
        {account_id: 'other', id: 'primary', selected: true},
    ];
    const events = [
        {account_id: 'active', calendar_id: 'primary', id: 'kept', status: 'confirmed'},
        {account_id: 'active', calendar_id: 'hidden', id: 'hidden-calendar', status: 'confirmed'},
        {account_id: 'other', calendar_id: 'primary', id: 'other-account', status: 'confirmed'},
        {account_id: 'active', calendar_id: 'primary', id: 'cancelled', status: 'cancelled'},
    ];
    assert.deepEqual(
        selectedGoogleEvents(events, calendars, 'active').map(event => event.id),
        ['kept']);
    assert.deepEqual(selectedGoogleEvents(events, calendars, null), []);
});
