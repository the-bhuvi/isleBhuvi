// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

/** Returns only the explicitly selected account; there is no fallback to another Google identity. */
export function activeGoogleAccount(accounts, activeId) {
    return activeId ? accounts.find(account => account.id === activeId) ?? null : null;
}

/** The connection action stays available in every page mode until the selected account is connected. */
export function showGoogleConnectAction(account, authentication) {
    return !account?.connected || authentication?.state === 'pending';
}

/** Events are restricted to the active account and its selected calendars. */
export function selectedGoogleEvents(events, calendars, activeId) {
    if (!activeId)
        return [];
    const selected = new Set(calendars
        .filter(calendar => calendar.account_id === activeId && calendar.selected)
        .map(calendar => `${calendar.account_id}\n${calendar.id}`));
    return events.filter(event =>
        event.account_id === activeId
        && selected.has(`${event.account_id}\n${event.calendar_id}`)
        && event.status !== 'cancelled');
}
