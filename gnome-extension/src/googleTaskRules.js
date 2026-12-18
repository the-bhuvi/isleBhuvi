// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

/** Google Tasks due dates are dates, never instants with a user-visible time. */
export function parseGoogleDueDate(value) {
    if (!value)
        return null;
    const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
    if (!match)
        return undefined;
    const year = Number(match[1]);
    const month = Number(match[2]);
    const day = Number(match[3]);
    const date = new Date(Date.UTC(year, month - 1, day));
    if (date.getUTCFullYear() !== year || date.getUTCMonth() !== month - 1 || date.getUTCDate() !== day)
        return undefined;
    return value;
}

/** A date-only Google due date formatted in the desktop's locale without a timezone shift. */
export function formatGoogleDueDate(value, locale) {
    if (parseGoogleDueDate(value) === undefined || !value)
        return '';
    const [year, month, day] = value.split('-').map(Number);
    return new Intl.DateTimeFormat(locale, {dateStyle: 'medium'}).format(new Date(year, month - 1, day));
}

export function googleTaskKey(task) {
    return `${task.account_id}\n${task.task_list_id}\n${task.id}`;
}

export function isGoogleTaskVisible(task, showCompleted) {
    // Hidden is Google's clear: hidden tasks are never shown, completed or not.
    return !task.deleted && !task.hidden && (showCompleted || !task.completed);
}
