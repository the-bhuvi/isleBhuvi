// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

// Reminders, the right half of the Focus page (focus.js), in dark mode: an orange title and
// count, a ring and a hairline per reminder, and a last row to add one; a ticked one is struck, then goes.

import Clutter from 'gi://Clutter';
import GObject from 'gi://GObject';
import St from 'gi://St';

import {VERTICAL} from '../compat.js';
import {iconButton, label, underGear, wrapLines} from '../widgets.js';
import {formatGoogleDueDate, googleTaskKey, isGoogleTaskVisible, parseGoogleDueDate} from '../googleTaskRules.js';
import {Page} from './page.js';

/** How long the dot takes to pop into the ring. */
const TICK_MS = 200;
/** A ticked reminder stays this long, struck through, so a second tap can undo it. */
const LINGER_MS = 900;
/** How long it takes to fade and fold away. */
const LEAVE_MS = 260;
/** The strike drawn across the title, and a new reminder opening its row. */
const STRIKE_MS = 180;
const ARRIVE_MS = 220;
/** A reminder's title holds at most this many characters: isled refuses a longer one (todo.rs `MAX_TITLE`). */
const MAX_TITLE = 200;

/** Calls `callback(hovered)` as the pointer comes onto `actor` or leaves it, as St's `hover` would, but
 * without the :hover restyle of all inside it (for rows with no :hover style). */
export function onHover(actor, callback) {
    let hovered = false;
    const set = value => {
        if (value === hovered)
            return;
        hovered = value;
        callback(value);
    };
    actor.connect('enter-event', () => {
        set(true);
        return Clutter.EVENT_PROPAGATE;
    });
    actor.connect('leave-event', (_actor, event) => {
        const related = event.get_related();
        if (!related || !actor.contains(related))
            set(false);
        return Clutter.EVENT_PROPAGATE;
    });
    actor.connect('notify::mapped', () => {
        if (!actor.mapped)
            set(false);
    });
}

/** A reminder's row, never shorter than it wants: the list's scroll view lays rows out at their minimum
 * height, and a box takes a wrapped title's minimum as one line. */
const ReminderRow = GObject.registerClass(
class ReminderRow extends St.BoxLayout {
    /** Natural height as the minimum too. */
    vfunc_get_preferred_height(forWidth) {
        const [, natural] = super.vfunc_get_preferred_height(forWidth);
        return [natural, natural];
    }

    /** Shorter only while opening or folding: its contents keep their full height, cut below. Squeezed,
     * St would draw the ring at that size and keep it, blurred, once the row is whole. */
    vfunc_allocate(box) {
        const [, natural] = super.vfunc_get_preferred_height(box.get_width());
        if (box.get_height() >= natural) {
            super.vfunc_allocate(box);
            return;
        }
        const full = box.copy();
        full.y2 = box.y1 + natural;
        super.vfunc_allocate(full);
        this.set_allocation(box);
    }
});

// The reminder list, kept in isled's todo store.
export const TasksPage = GObject.registerClass(
class TasksPage extends Page {
    /** `height` is the expanded island's page height. */
    _init(daemon, {height}) {
        super._init(daemon, {
            style_class: 'isle-page isle-reminders',
            layout_manager: new Clutter.BinLayout(),
            height,
        });
        this.name = 'reminders';
        /** The reminder being renamed, if any; the list holds still meanwhile. */
        this._renaming = null;
        /** Reminders ticked a moment ago, on their way out; the list holds still meanwhile. */
        this._leaving = new Set();
        /** Ticked and gone, until isled reports them done. */
        this._gone = new Set();
        /** Each shown reminder's row by id, kept while the reminder is unchanged. */
        this._rows = new Map();
        this._mode = 'local';
        this._googleAccounts = [];
        this._googleTaskLists = [];
        this._googleTasks = [];
        this._googleTaskSyncStatus = [];
        this._googleAccountId = null;
        this._googleTargetListId = null;
        this._showGoogleCompleted = false;
        this._googleRows = new Map();
        this._googleEditing = null;
        this._googleRetryMs = 60 * 1000;

        const column = new St.BoxLayout({...VERTICAL, x_expand: true, y_expand: true});
        column.add_child(this._buildHeader());
        column.add_child(this._buildGoogleControls());
        this._list = new St.BoxLayout({...VERTICAL, style_class: 'isle-reminder-list'});
        this._scroll = new St.ScrollView({
            style_class: 'isle-reminder-scroll',
            hscrollbar_policy: St.PolicyType.NEVER,
            // Scrolls with the wheel or touchpad; no scrollbar over the list.
            vscrollbar_policy: St.PolicyType.EXTERNAL,
            x_expand: true,
            y_expand: true,
        });
        this._scroll.set_child(this._list);
        this._newRow = this._buildNewRow();
        this._googleStatus = label('', 'isle-reminders-empty', {visible: false, x_align: Clutter.ActorAlign.CENTER});
        // Under the new row when there are none.
        this._empty = label('', 'isle-reminders-empty', {x_align: Clutter.ActorAlign.CENTER, y_expand: true});
        const middle = new St.Widget({layout_manager: new Clutter.BinLayout(), x_expand: true, y_expand: true});
        middle.add_child(this._scroll);
        middle.add_child(this._empty);
        column.add_child(middle);
        column.add_child(this._googleStatus);
        this.add_child(column);

        this.watch(['tasks'], () => this._update());
        this.watch(['googleAccounts'], () => {
            this._readGoogleData();
            this._syncGoogleControls();
            this._update();
            this._requestGoogleTaskSync();
        });
        this.watch(['googleTaskLists', 'googleTasks'], () => {
            this._readGoogleData();
            this._syncGoogleControls();
            this._update();
        });
        this.watch(['googleTaskSyncStatus'], () => this._googleSyncChanged());
        this._readGoogleData();
        this._syncGoogleControls();
        this._requestGoogleTaskSync();
        this._scheduleGoogleTaskRefresh();
        this._update();
    }

    /** Open and done alike, as isled has them. */
    _tasks() {
        return this.daemon.state.tasks ?? [];
    }

    _readGoogleData() {
        this._googleAccounts = this.daemon.state.googleAccounts ?? [];
        this._googleTaskLists = this.daemon.state.googleTaskLists ?? [];
        this._googleTasks = this.daemon.state.googleTasks ?? [];
        this._googleTaskSyncStatus = this.daemon.state.googleTaskSyncStatus ?? [];
        if (!this._googleAccounts.some(account => account.id === this._googleAccountId)) {
            this._googleAccountId = this._googleAccounts.find(account => account.connected)?.id ??
                this._googleAccounts[0]?.id ?? null;
        }
    }

    _activeGoogleAccount() {
        return this._googleAccounts.find(account => account.id === this._googleAccountId) ?? null;
    }

    _activeGoogleLists() {
        const account = this._activeGoogleAccount();
        return this._googleTaskLists.filter(list => list.account_id === account?.id);
    }

    _selectedGoogleLists() {
        return this._activeGoogleLists().filter(list => list.selected);
    }

    _syncGoogleControls() {
        const google = this._mode === 'google';
        this._googleStatus.visible = false;
        this._pageTitle.text = google ? 'Google Tasks' : 'Reminders';
        this._localMode.checked = !google;
        this._googleMode.checked = google;
        this._accountButton.visible = google && this._googleAccounts.length > 1;
        this._refreshGoogleButton.visible = google;
        this._completedButton.visible = google;
        this._completedButton.checked = this._showGoogleCompleted;
        this._completedButton.label = this._showGoogleCompleted ? 'Hide done' : 'Show done';
        this._googleListScroll.visible = google && this._activeGoogleLists().length > 0;
        this._googleListButtons.destroy_all_children();
        for (const list of this._activeGoogleLists()) {
            const button = new St.Button({
                label: list.title,
                toggle_mode: true,
                checked: list.selected,
                style_class: 'isle-button-flat',
                can_focus: true,
            });
            button.connect('clicked', async () => {
                const selected = button.checked;
                const {error} = await this.daemon.attempt(
                    'google',
                    'SetTaskListSelected',
                    list.account_id,
                    list.id,
                    selected);
                if (error) {
                    button.checked = list.selected;
                    this._setGoogleMessage(error);
                    return;
                }
                if (selected)
                    this._googleTargetListId = list.id;
                else if (this._googleTargetListId === list.id)
                    this._googleTargetListId = this._activeGoogleLists()
                        .find(other => other.id !== list.id && other.selected)?.id ?? null;
                if (selected)
                    this._requestGoogleTaskSync(true);
            });
            this._googleListButtons.add_child(button);
        }
        const account = this._activeGoogleAccount();
        const accountIndex = this._googleAccounts.findIndex(item => item.id === account?.id);
        this._accountButton.label = account?.email ?? (accountIndex >= 0
            ? `Account ${accountIndex + 1}/${this._googleAccounts.length}`
            : 'Google account');
        this._newRow.visible = !google || Boolean(account?.connected && this._selectedGoogleLists().length);
        this._addButton.visible = !google || Boolean(account?.connected && this._selectedGoogleLists().length);
        this._entry.hint_text = google ? 'New Google task' : 'New reminder';
        this._googleDetails.visible = google && Boolean(account?.connected && this._selectedGoogleLists().length);
        this._syncGoogleStatus();
    }

    _syncGoogleStatus() {
        if (this._mode !== 'google') {
            this._googleStatus.visible = false;
            return;
        }
        const account = this._activeGoogleAccount();
        let message = '';
        if (!account) {
            message = 'No Google account is connected.';
        } else if (!account.connected) {
            message = 'Google is disconnected; cached tasks are still available.';
        } else {
            const status = this._googleTaskSyncStatus.find(item => item.account_id === account.id);
            if (status?.error)
                message = status.error;
            else if (status?.state === 'syncing')
                message = 'Syncing Google Tasks…';
        }
        this._googleStatus.text = message;
        this._googleStatus.visible = Boolean(message);
    }

    _setGoogleMessage(message) {
        this._googleStatus.text = message;
        this._googleStatus.visible = Boolean(message);
    }

    _setMode(mode) {
        if (this._mode === mode)
            return;
        if (this._renaming !== null || this._leaving.size)
            return;
        this._stopAdding();
        this._resetGoogleForm();
        this._mode = mode;
        for (const row of this._rows.values())
            row.destroy();
        this._rows.clear();
        this._known = new Set();
        for (const row of this._googleRows.values())
            row.destroy();
        this._googleRows.clear();
        this._syncGoogleControls();
        this._update();
        if (mode === 'google')
            this._requestGoogleTaskSync();
    }

    _nextGoogleAccount() {
        if (this._googleAccounts.length < 2)
            return;
        this._resetGoogleForm();
        const index = this._googleAccounts.findIndex(account => account.id === this._googleAccountId);
        this._googleAccountId = this._googleAccounts[(index + 1) % this._googleAccounts.length].id;
        this._googleTargetListId = null;
        this._syncGoogleControls();
        this._update();
    }

    _requestGoogleTaskSync(force = false) {
        if (!this._googleAccounts.some(account => account.connected))
            return;
        if (force)
            this._googleRetryMs = 60 * 1000;
        this.daemon.call('google', 'RefreshTasks');
    }

    _scheduleGoogleTaskRefresh(delay = 15 * 60 * 1000) {
        this.later('google-task-refresh', delay, () => {
            this._requestGoogleTaskSync();
            this._scheduleGoogleTaskRefresh();
        }, {keep: true});
    }

    _googleSyncChanged() {
        this._readGoogleData();
        this._syncGoogleStatus();
        this._update();
        const account = this._activeGoogleAccount();
        const status = this._googleTaskSyncStatus.find(item => item.account_id === account?.id);
        if (status?.state === 'error') {
            this._scheduleGoogleTaskRefresh(this._googleRetryMs);
            this._googleRetryMs = Math.min(15 * 60 * 1000, this._googleRetryMs * 2);
        } else if (status?.state === 'synced') {
            this._googleRetryMs = 60 * 1000;
            this._scheduleGoogleTaskRefresh();
        }
    }

    _resetGoogleForm() {
        this._googleEditing = null;
        this._entry.text = '';
        this._googleNotes.text = '';
        this._googleDue.text = '';
        this._googleAction.label = 'Add task';
        this._googleCancel.visible = false;
        this._setGoogleMessage('');
    }

    _editGoogleTask(task) {
        if (!this._activeGoogleAccount()?.connected)
            return;
        this._googleEditing = task;
        this._entry.text = task.title;
        this._googleNotes.text = task.notes ?? '';
        this._googleDue.text = task.due_date ?? '';
        this._googleAction.label = 'Save task';
        this._googleCancel.visible = true;
        this._entry.grab_key_focus();
        this._entry.clutter_text.set_selection(0, -1);
    }

    async _saveGoogleTask() {
        const title = this._entry.text.trim();
        const notes = this._googleNotes.text;
        const dueDate = parseGoogleDueDate(this._googleDue.text.trim());
        if (!title) {
            this._setGoogleMessage('A Google task needs a title.');
            return;
        }
        if (title.length > 1024 || notes.length > 8192) {
            this._setGoogleMessage('The title or notes exceed Google Tasks limits.');
            return;
        }
        if (dueDate === undefined) {
            this._setGoogleMessage('Use a date in YYYY-MM-DD format.');
            return;
        }
        const account = this._activeGoogleAccount();
        if (!account?.connected) {
            this._setGoogleMessage('Connect the Google account before changing tasks.');
            return;
        }
        let error;
        if (this._googleEditing) {
            const task = this._googleEditing;
            ({error} = await this.daemon.attempt(
                'google',
                'UpdateTask',
                task.account_id,
                task.task_list_id,
                task.id,
                task.etag ?? '',
                title,
                notes,
                dueDate ?? ''));
        } else {
            const list = this._selectedGoogleLists().find(item => item.id === this._googleTargetListId) ??
                this._selectedGoogleLists()[0];
            if (!list) {
                this._setGoogleMessage('Select a Google task list first.');
                return;
            }
            ({error} = await this.daemon.attempt(
                'google',
                'CreateTask',
                account.id,
                list.id,
                title,
                notes,
                dueDate ?? ''));
        }
        if (error) {
            this._setGoogleMessage(error);
            this._requestGoogleTaskSync(true);
            return;
        }
        this._resetGoogleForm();
        this._revealNew();
    }

    // Building

    /** "Reminders", the count of open ones, and +. */
    _buildHeader() {
        const header = new St.BoxLayout({style_class: 'isle-reminders-header'});
        this._pageTitle = label('Reminders', 'isle-reminders-title', {x_expand: true});
        header.add_child(this._pageTitle);
        this._count = label('', 'isle-reminders-count');
        header.add_child(this._count);
        // A small round button, as the other pages' actions, on the page's right edge.
        this._addButton = iconButton('isle-plus-symbolic', 'isle-button-round isle-button-small isle-reminders-add',
            () => this._focusNew(), {size: 13, accessibleName: 'New reminder'});
        this._addButton.y_align = Clutter.ActorAlign.CENTER;
        underGear(this._addButton);
        header.add_child(this._addButton);
        return header;
    }

    _buildGoogleControls() {
        const controls = new St.BoxLayout({...VERTICAL, spacing: 3});
        const row = new St.BoxLayout({style_class: 'isle-reminders-header', spacing: 4});
        this._localMode = new St.Button({label: 'Isle', toggle_mode: true, checked: true, style_class: 'isle-button-flat'});
        this._googleMode = new St.Button({label: 'Google', toggle_mode: true, style_class: 'isle-button-flat'});
        this._localMode.connect('clicked', () => this._setMode('local'));
        this._googleMode.connect('clicked', () => this._setMode('google'));
        row.add_child(this._localMode);
        row.add_child(this._googleMode);
        this._accountButton = new St.Button({label: 'Account', style_class: 'isle-button-flat', visible: false});
        this._accountButton.connect('clicked', () => this._nextGoogleAccount());
        row.add_child(this._accountButton);
        this._refreshGoogleButton = new St.Button({label: 'Refresh', style_class: 'isle-button-flat', visible: false});
        this._refreshGoogleButton.connect('clicked', () => this._requestGoogleTaskSync(true));
        row.add_child(this._refreshGoogleButton);
        this._completedButton = new St.Button({
            label: 'Show done',
            toggle_mode: true,
            style_class: 'isle-button-flat',
            visible: false,
        });
        this._completedButton.connect('clicked', () => {
            this._showGoogleCompleted = this._completedButton.checked;
            this._update();
        });
        row.add_child(this._completedButton);
        controls.add_child(row);
        this._googleListButtons = new St.BoxLayout({spacing: 4});
        this._googleListScroll = new St.ScrollView({
            hscrollbar_policy: St.PolicyType.NEVER,
            vscrollbar_policy: St.PolicyType.NEVER,
            x_expand: true,
            visible: false,
        });
        this._googleListScroll.set_child(this._googleListButtons);
        controls.add_child(this._googleListScroll);
        return controls;
    }

    // The last row: a faint ring and a field, where typing a title and Enter adds it.
    _buildNewRow() {
        // Never y_expand: its column fills the row, and that would pass up (see `_row`).
        const row = new St.BoxLayout({style_class: 'isle-reminder isle-reminder-new', y_expand: false});
        row.add_child(new St.Widget({style_class: 'isle-reminder-check faint', y_align: Clutter.ActorAlign.CENTER}));
        const column = new St.BoxLayout({...VERTICAL, x_expand: true, y_expand: true});
        this._entry = new St.Entry({style_class: 'isle-reminder-field', hint_text: 'New reminder', can_focus: true, x_expand: true});
        const content = new St.BoxLayout({style_class: 'isle-reminder-content', y_expand: true});
        content.add_child(this._entry);
        column.add_child(content);
        this._googleDetails = new St.BoxLayout({...VERTICAL, spacing: 4, visible: false});
        this._googleNotes = new St.Entry({
            style_class: 'isle-reminder-field',
            hint_text: 'Notes (optional)',
            can_focus: true,
            x_expand: true,
        });
        this._googleDue = new St.Entry({
            style_class: 'isle-reminder-field',
            hint_text: 'Due date YYYY-MM-DD (optional)',
            can_focus: true,
            x_expand: true,
        });
        this._googleDetails.add_child(this._googleNotes);
        this._googleDetails.add_child(this._googleDue);
        const actions = new St.BoxLayout({spacing: 4});
        this._googleAction = new St.Button({label: 'Add task', style_class: 'isle-button-flat'});
        this._googleAction.connect('clicked', () => this._add());
        this._googleCancel = new St.Button({label: 'Cancel', style_class: 'isle-button-flat', visible: false});
        this._googleCancel.connect('clicked', () => this._resetGoogleForm());
        actions.add_child(this._googleAction);
        actions.add_child(this._googleCancel);
        this._googleDetails.add_child(actions);
        column.add_child(this._googleDetails);
        // Over the limit, the field says so under it, and Enter keeps what was typed.
        this._limit = label('', 'isle-reminder-limit', {visible: false});
        column.add_child(this._limit);
        row.add_child(column);

        const text = this._entry.clutter_text;
        text.connect('text-changed', () => this._syncLimit());
        // Enter adds it and leaves the field ready for the next.
        text.connect('activate', () => this._add());
        // A click takes the keyboard (see the controller's `_onFieldPress`); Esc or a click outside gives it back.
        text.connect('key-press-event', (_text, event) => {
            if (event.get_key_symbol() !== Clutter.KEY_Escape)
                return Clutter.EVENT_PROPAGATE;
            this._stopAdding();
            return Clutter.EVENT_STOP;
        });
        return row;
    }

    /** The + button: into the new row's field, scrolled into view. */
    _focusNew() {
        if (!this._newRow.visible)
            return;
        this.emit('request-keyboard', true);
        this._entry.grab_key_focus();
        this._revealNew();
    }

    /** Scrolls to the bottom once the list has laid out. */
    _revealNew() {
        this.later('reveal-new', 40, () => {
            const adjustment = this._scroll.vadjustment;
            adjustment.ease(adjustment.upper - adjustment.page_size, {duration: 200, mode: Clutter.AnimationMode.EASE_OUT_QUAD});
        });
    }

    /** Sends the typed title to isled. */
    async _add() {
        if (this._mode === 'google') {
            await this._saveGoogleTask();
            return;
        }
        const text = this._entry.text.trim();
        if (!text || this._syncLimit())
            return;
        this._entry.text = '';
        const {error} = await this.daemon.attemptQuietly('todo', 'Add', text);
        // Refused (the list full, say): the title back in the field, and why under it.
        if (error && !this._entry.text) {
            this._entry.text = text;
            this._limit.text = error[0].toUpperCase() + error.slice(1);
            this._limit.visible = true;
            return;
        }
        this._revealNew();
    }

    /** Whether the typed title is past `MAX_TITLE`; says so under the field while it is. */
    _syncLimit() {
        const over = [...this._entry.text.trim()].length - MAX_TITLE;
        this._limit.visible = over > 0;
        if (over > 0)
            this._limit.text = `At most ${MAX_TITLE} characters: ${over} too many`;
        return over > 0;
    }

    /** Clears the field and gives the keyboard back if it had it. */
    _stopAdding() {
        this._entry.text = '';
        if (this._entry.clutter_text.has_key_focus())
            this.emit('request-keyboard', false);
    }

    // Showing

    /** Brings the rows in line with isled's list, unless a rename or a tick is under way. */
    _update() {
        if (this._mode === 'google') {
            this._updateGoogle();
            return;
        }
        if (this._renaming !== null || this._leaving.size > 0)
            return;
        const tasks = this._tasks();
        const open = tasks.filter(task => !task.done);
        // Forgotten once isled has them done, or gone for another reason.
        this._gone = new Set(open.filter(task => this._gone.has(task.id)).map(task => task.id));
        const shown = open.filter(task => !this._gone.has(task.id)).sort((a, b) => a.id - b.id);
        this._count.text = String(shown.length);

        // The field stays in place, with what is typed in it and its focus, while the rows above it are
        // rebuilt: taking it off the stage, even for a moment, would drop the keyboard focus.
        if (!this._newRow.get_parent())
            this._list.add_child(this._newRow);
        // The rows of unchanged reminders stay; those of changed or gone ones go.
        const keys = new Map(shown.map(task => [task.id, JSON.stringify(task)]));
        const going = [...this._rows].filter(([id, row]) => keys.get(id) !== row._key);
        // A row's field losing its focus as it is destroyed upsets the input method: let go of it first.
        const focus = global.stage.get_key_focus();
        if (focus && going.some(([, row]) => row.contains(focus)))
            global.stage.set_key_focus(null);
        for (const [id, row] of going) {
            row.destroy();
            this._rows.delete(id);
        }
        // One added while the list is on screen opens its row; on first showing, all are there.
        const known = this.mapped ? this._known : null;
        let previous = null;
        for (const task of shown) {
            let row = this._rows.get(task.id);
            if (!row) {
                row = this._row(task);
                row._key = keys.get(task.id);
                this._rows.set(task.id, row);
                if (previous)
                    this._list.insert_child_above(row, previous);
                else
                    this._list.insert_child_at_index(row, 0);
                if (known && !known.has(task.id))
                    this._arrive(row);
            } else if (row.get_previous_sibling() !== previous) {
                if (previous)
                    this._list.set_child_above_sibling(row, previous);
                else
                    this._list.set_child_below_sibling(row, null);
            }
            previous = row;
        }
        this._known = new Set(shown.map(task => task.id));
        this._empty.visible = shown.length === 0;
        this._empty.text = tasks.length > shown.length ? 'All done' : 'No reminders';
    }

    _updateGoogle() {
        for (const row of this._googleRows.values())
            row.destroy();
        this._googleRows.clear();
        const account = this._activeGoogleAccount();
        const selectedLists = this._selectedGoogleLists();
        const listIds = new Set(selectedLists.map(list => list.id));
        const tasks = this._googleTasks
            .filter(task => task.account_id === account?.id && listIds.has(task.task_list_id))
            .filter(task => isGoogleTaskVisible(task, this._showGoogleCompleted))
            .sort((left, right) => {
                if (left.completed !== right.completed)
                    return Number(left.completed) - Number(right.completed);
                return (left.due_date ?? '9999-99-99').localeCompare(right.due_date ?? '9999-99-99') ||
                    left.title.localeCompare(right.title);
            });
        this._count.text = String(tasks.filter(task => !task.completed).length);
        let index = 0;
        for (const task of tasks) {
            const row = this._googleTaskRow(task);
            this._googleRows.set(googleTaskKey(task), row);
            this._list.insert_child_at_index(row, index++);
        }
        if (this._newRow.get_parent() !== this._list)
            this._list.add_child(this._newRow);
        const available = this._googleTasks.filter(task =>
            task.account_id === account?.id && listIds.has(task.task_list_id) && !task.deleted);
        this._empty.visible = tasks.length === 0;
        if (!account)
            this._empty.text = 'No Google account connected';
        else if (!this._activeGoogleLists().length)
            this._empty.text = 'No Google task lists';
        else if (!selectedLists.length)
            this._empty.text = 'Select a Google task list';
        else if (!account.connected && !available.length)
            this._empty.text = 'No cached Google tasks';
        else if (available.length && available.every(task => task.completed || task.hidden))
            this._empty.text = 'All Google tasks done';
        else
            this._empty.text = 'No Google tasks';
        this._syncGoogleStatus();
    }

    _googleTaskRow(task) {
        const account = this._googleAccounts.find(item => item.id === task.account_id);
        const row = new ReminderRow({style_class: 'isle-reminder', reactive: true, y_expand: false});
        const dot = new St.Widget({
            style_class: 'isle-reminder-dot',
            visible: task.completed,
            x_expand: true,
            y_expand: true,
        });
        const check = new St.Button({
            style_class: 'isle-reminder-check',
            child: dot,
            toggle_mode: true,
            checked: task.completed,
            accessible_name: task.completed ? 'Reopen Google task' : 'Complete Google task',
            y_align: Clutter.ActorAlign.START,
            reactive: Boolean(account?.connected),
        });
        row.add_child(check);

        const column = new St.BoxLayout({...VERTICAL, x_expand: true});
        const content = new St.BoxLayout({style_class: 'isle-reminder-content', x_expand: true});
        const title = label(task.title, `isle-reminder-title${task.completed ? ' done' : ''}`, {
            reactive: Boolean(account?.connected),
            x_expand: true,
        });
        wrapLines(title);
        title.connect('button-release-event', () => {
            this._editGoogleTask(task);
            return Clutter.EVENT_STOP;
        });
        content.add_child(title);
        const edit = new St.Button({
            label: 'Edit',
            style_class: 'isle-button-flat',
            can_focus: true,
            reactive: Boolean(account?.connected),
        });
        edit.connect('clicked', () => this._editGoogleTask(task));
        content.add_child(edit);
        let removing = false;
        const remove = iconButton('isle-close-symbolic', 'isle-button-flat isle-reminder-remove', async () => {
            if (removing || !account?.connected)
                return;
            removing = true;
            const {error} = await this.daemon.attempt(
                'google',
                'DeleteTask',
                task.account_id,
                task.task_list_id,
                task.id,
                task.etag ?? '');
            if (error) {
                removing = false;
                this._setGoogleMessage(error);
                this._requestGoogleTaskSync(true);
            }
        }, {size: 9, accessibleName: 'Delete Google task'});
        content.add_child(remove);
        column.add_child(content);

        const details = [];
        if (task.due_date)
            details.push(`Due ${formatGoogleDueDate(task.due_date)}`);
        const list = this._googleTaskLists.find(item =>
            item.account_id === task.account_id && item.id === task.task_list_id);
        if (list)
            details.push(list.title);
        if (task.hidden)
            details.push('Hidden');
        if (details.length)
            column.add_child(label(details.join(' · '), 'isle-reminders-count'));
        if (task.notes)
            column.add_child(label(task.notes, 'isle-reminder-title'));
        column.add_child(new St.Widget({style_class: 'isle-reminder-line'}));
        row.add_child(column);

        check.connect('clicked', () => this._setGoogleTaskCompleted(task, check.checked, check));
        return row;
    }

    async _setGoogleTaskCompleted(task, completed, check) {
        const {error} = await this.daemon.attempt(
            'google',
            'SetTaskCompleted',
            task.account_id,
            task.task_list_id,
            task.id,
            task.etag ?? '',
            completed);
        if (error) {
            check.checked = task.completed;
            this._setGoogleMessage(error);
            this._requestGoogleTaskSync(true);
        }
    }

    /** Opens `row` from nothing to its height, fading in, while the rows below make room. */
    _arrive(row) {
        // At the list's width: a title that wraps is taller.
        const [, height] = row.get_preferred_height(this._list.width || -1);
        row.clip_to_allocation = true;
        row.height = 0;
        row.opacity = 0;
        // Rebuilt by the next update before it ended, it is stopped while torn down: leave it be then.
        let gone = false;
        row.connect('destroy', () => (gone = true));
        row.ease({
            height,
            opacity: 255,
            duration: ARRIVE_MS,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            onStopped: () => {
                if (gone)
                    return;
                row.height = -1;
                row.clip_to_allocation = false;
            },
        });
    }

    /** One reminder: tick ring, title (click to rename), hover × and hairline. */
    _row(task) {
        // Never y_expand: its column fills it, and once a child changes (a rename) the row would ask to
        // expand too and take all the list's room.
        const row = new ReminderRow({style_class: 'isle-reminder', reactive: true, y_expand: false});

        // The tick box: a ring, and a dot that pops into it when ticked.
        const dot = new St.Widget({style_class: 'isle-reminder-dot', scale_x: 0, scale_y: 0, x_expand: true, y_expand: true});
        dot.set_pivot_point(0.5, 0.5);
        // By the first line of a title that wraps.
        const check = new St.Button({
            style_class: 'isle-reminder-check',
            child: dot,
            accessible_name: 'Mark as done',
            y_align: Clutter.ActorAlign.START,
        });
        row.add_child(check);

        // The title over a hairline that runs from the text to the edge.
        const column = new St.BoxLayout({...VERTICAL, x_expand: true, y_expand: true});
        const content = new St.BoxLayout({style_class: 'isle-reminder-content', y_expand: true});
        const titleBox = new St.Widget({style_class: 'isle-reminder-title-box', layout_manager: new Clutter.BinLayout(),
            x_expand: true, y_align: Clutter.ActorAlign.CENTER});
        const title = label(task.title, 'isle-reminder-title', {reactive: true, x_expand: true});
        // A long one wraps, to be read whole.
        wrapLines(title);
        // Click the title to rename it in place.
        title.connect('button-release-event', () => {
            // One rename at a time: starting another would rebuild the list mid focus change.
            if (this._renaming === null && !this._leaving.has(task.id))
                this._startRenaming(titleBox, title, task);
            return Clutter.EVENT_STOP;
        });
        // As wide as the box, scaled from the left to the text's width when ticked.
        const strike = new St.Widget({style_class: 'isle-reminder-strike', scale_x: 0, x_expand: true, y_align: Clutter.ActorAlign.CENTER});
        strike.set_pivot_point(0, 0.5);
        titleBox.add_child(title);
        titleBox.add_child(strike);
        content.add_child(titleBox);

        // × appears while the pointer is on the row.
        // Once: a double click would ask isled to delete what is already gone.
        let removing = false;
        const remove = iconButton('isle-close-symbolic', 'isle-button-flat isle-reminder-remove', () => {
            if (!removing) {
                removing = true;
                this.daemon.call('todo', 'Remove', task.id);
            }
        }, {size: 9, accessibleName: 'Delete reminder'});
        remove.opacity = 0;
        onHover(row, hovered => remove.ease({opacity: hovered ? 255 : 0, duration: 120}));
        content.add_child(remove);
        column.add_child(content);
        column.add_child(new St.Widget({style_class: 'isle-reminder-line'}));
        row.add_child(column);

        check.connect('clicked', () => this._tick(task, {row, check, dot, title, strike}));
        return row;
    }

    // Ticks a reminder: the ring turns orange with a dot in it, the title is struck through, it lingers
    // a moment (a second tap undoes it), then fades and folds away.
    _tick(task, {row, check, dot, title, strike}) {
        // Folding away already: too late to undo. A flag, not `reactive`: that restyles the box (:insensitive).
        if (row._folding)
            return;
        const name = `leave-${task.id}`;
        const pop = shown => {
            dot.remove_all_transitions();
            dot.ease({
                scale_x: shown ? 1 : 0,
                scale_y: shown ? 1 : 0,
                duration: TICK_MS,
                mode: shown ? Clutter.AnimationMode.EASE_OUT_BACK : Clutter.AnimationMode.EASE_OUT_QUAD,
            });
        };
        if (this._leaving.has(task.id)) {
            this.cancel(name);
            this._leaving.delete(task.id);
            check.remove_style_pseudo_class('checked');
            check.accessible_name = 'Mark as done';
            title.remove_style_class_name('done');
            pop(false);
            strike.remove_transition('scale-x');
            strike.ease({scale_x: 0, duration: STRIKE_MS, mode: Clutter.AnimationMode.EASE_OUT_QUAD});
            return;
        }
        // The text's own width, as laid out (cut short with … when long); measured before restyling.
        // The strike's box, not the title's: the title is off it while being renamed.
        const box = strike.get_parent()?.width ?? 0;
        const [textWidth] = title.clutter_text.get_layout().get_pixel_size();
        this._leaving.add(task.id);
        check.add_style_pseudo_class('checked');
        check.accessible_name = 'Not done';
        // On the title alone: on the row it restyled every widget in it, in the click's frame.
        title.add_style_class_name('done');
        pop(true);
        // Struck through from the left, as the dot pops in.
        strike.remove_transition('scale-x');
        strike.ease({
            scale_x: box > 0 ? Math.min(1, textWidth / box) : 1,
            duration: STRIKE_MS,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
        });
        this.later(name, LINGER_MS, () => {
            // Folds away: the rows below slide up into its place; too late now to undo.
            row._folding = true;
            row.clip_to_allocation = true;
            row.ease({
                opacity: 0,
                height: 0,
                duration: LEAVE_MS,
                mode: Clutter.AnimationMode.EASE_OUT_QUAD,
                onStopped: () => {
                    // Already settled by `onDeactivate`, whose rebuild is what stopped this; or Isle stopped.
                    if (this._destroyed || !this._leaving.delete(task.id))
                        return;
                    this._gone.add(task.id);
                    this.daemon.call('todo', 'SetDone', task.id, true);
                    this._update();
                },
            });
        });
    }

    // Renaming

    /** Swaps the title for a field; Enter or a click away saves, Esc cancels. */
    _startRenaming(titleBox, title, task) {
        const entry = new St.Entry({style_class: 'isle-reminder-field', text: task.title, x_expand: true, can_focus: true});
        titleBox.replace_child(title, entry);
        this._renaming = task.id;
        // Built anew once renamed, with its title back in place of the field.
        this._rows.get(task.id)._key = null;
        this.emit('request-keyboard', true);
        entry.grab_key_focus();
        entry.clutter_text.set_selection(0, -1);

        let finished = false;
        const finish = save => {
            if (finished)
                return;
            finished = true;
            const text = entry.text.trim();
            if (this._renaming === task.id)
                this._renaming = null;
            if (save && text && text !== task.title)
                this.daemon.call('todo', 'Rename', task.id, text);
            // After this event: it may come as focus moves, and the entry must outlive the move. Kept as the page
            // goes (a click outside closes it): its title must come back in place of the field.
            this.later('renamed', 0, () => {
                this._update();
                this._releaseKeyboard();
            }, {keep: true});
        };
        entry.clutter_text.connect('activate', () => finish(true));
        // Clicking elsewhere keeps the new name, as in Files.
        entry.clutter_text.connect('key-focus-out', () => finish(true));
        entry.clutter_text.connect('key-press-event', (_text, event) => {
            if (event.get_key_symbol() !== Clutter.KEY_Escape)
                return Clutter.EVENT_PROPAGATE;
            finish(false);
            return Clutter.EVENT_STOP;
        });
    }

    /** Gives the keyboard back, unless a field here still has it (focus moved from one to another). */
    _releaseKeyboard() {
        const focus = global.stage.get_key_focus();
        if (!focus || !this.contains(focus))
            this.emit('request-keyboard', false);
    }

    onActivate() {
        this._requestGoogleTaskSync();
        this._scheduleGoogleTaskRefresh();
        this._update();
    }

    /** Ends whatever was under way, so the list is settled next time. */
    onDeactivate() {
        this._stopAdding();
        // Nothing in the middle of anything: the list stays as it is, with no rebuild as the page goes.
        if (this._renaming === null && this._leaving.size === 0)
            return;
        const renaming = this._renaming !== null;
        this._renaming = null;
        // Closing cancels the linger: ticked ones are done now, so the list never stays frozen.
        for (const id of this._leaving) {
            this._gone.add(id);
            this.daemon.call('todo', 'SetDone', id, true);
        }
        this._leaving.clear();
        this._update();
        // The rename ends with the rebuild, but its own release is cancelled as the page goes.
        if (renaming)
            this.emit('request-keyboard', false);
    }
});
