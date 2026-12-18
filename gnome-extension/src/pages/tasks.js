// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

// Reminders, the right half of the Focus page (focus.js), in dark mode: an orange title and
// count, a ring and a hairline per reminder, and a last row to add one; a ticked one is struck, then goes.

import Clutter from 'gi://Clutter';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

import {VERTICAL, iconSize} from '../compat.js';
import {activeGoogleAccount, showGoogleConnectAction} from '../googleAccountRules.js';
import {icon, iconButton, label, underGear, wrapLines} from '../widgets.js';
import {formatGoogleDueDate, googleTaskKey, parseGoogleDueDate} from '../googleTaskRules.js';
import {Page} from './page.js';

/** A new task opens its row with the existing reminder animation. */
const ARRIVE_MS = 220;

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

/** The composer's row: as tall as its fields need, never the 24 px minimum of `.isle-reminder`.
 * A vertical box hands a child its minimum height, so this one must ask for its natural height as its
 * minimum too; unlike `ReminderRow` it never paints past a short allocation while it opens or folds. */
const ComposerRow = GObject.registerClass(
class ComposerRow extends St.BoxLayout {
    vfunc_get_preferred_height(forWidth) {
        const [, natural] = super.vfunc_get_preferred_height(forWidth);
        return [natural, natural];
    }
});

// The Reminders page shows the active Google Tasks list and its locally cached data.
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
        this._googleRefreshPending = false;
        this._googleMutations = new Set();
        this._googleTaskOverrides = new Map();
        this._googleTaskDeletions = new Set();
        this._googleTaskSiblings = new Map();
        this._googleListButtonsById = new Map();
        this._googleListOperationPending = false;
        this._googleComposerParentId = '';
        this._googleFormSaving = false;
        this._listEditorMode = null;
        this._deleteListArmed = false;
        this._completedCount = 0;

        const column = new St.BoxLayout({...VERTICAL, x_expand: true, y_expand: true});
        column.add_child(this._buildHeader());
        column.add_child(this._buildGoogleControls());
        this._list = new St.BoxLayout({...VERTICAL, style_class: 'isle-reminder-list', x_expand: true});
        this._openList = new St.BoxLayout({...VERTICAL, x_expand: true});
        this._completedLabel = label('Completed (0)', 'isle-reminder-title');
        this._completedChevron = new St.Icon({
            gicon: icon('isle-chevron-right-symbolic'),
            icon_size: iconSize(10),
            opacity: 178,
            y_align: Clutter.ActorAlign.CENTER,
        });
        const completedContent = new St.BoxLayout({style: 'spacing: 4px;'});
        completedContent.add_child(this._completedLabel);
        completedContent.add_child(this._completedChevron);
        this._completedHeader = new St.Button({
            style_class: 'isle-button-flat',
            child: completedContent,
            x_align: Clutter.ActorAlign.START,
            y_align: Clutter.ActorAlign.CENTER,
            can_focus: true,
            visible: false,
        });
        // A header row of its own height, as the Reminders title row: the section never borrows the
        // composer's last line for space. The chevron button stays centred in it.
        this._completedHeaderRow = new St.BoxLayout({
            style_class: 'isle-reminders-header',
            style: 'spacing: 0;',
            x_expand: true,
            visible: false,
        });
        this._completedHeaderRow.add_child(this._completedHeader);
        this._completedList = new St.BoxLayout({...VERTICAL, visible: false, x_expand: true});
        // The whole completed section is one allocated block after the open tasks, so collapsing or
        // expanding it can never reach back over the composer.
        this._completedSection = new St.BoxLayout({...VERTICAL, x_expand: true, visible: false});
        this._completedSection.add_child(this._completedHeaderRow);
        this._completedSection.add_child(this._completedList);
        this._completedHeader.connect('clicked', () => {
            this._showGoogleCompleted = !this._showGoogleCompleted;
            this._updateGoogle();
        });
        this._list.add_child(this._openList);
        this._list.add_child(this._completedSection);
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

        this.watch(['googleAccounts', 'googleActiveAccountId', 'googleAuthenticationStatus'], () => {
            const nextAccountId = this.daemon.state.googleActiveAccountId ?? null;
            if (nextAccountId !== this._googleAccountId) {
                // Nothing armed on one account carries over to another.
                this._disarmDeleteList();
                this._googleTargetListId = null;
                this._googleComposerParentId = '';
            }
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
        this.watch(['system'], () => {
            if (this.daemon.state.system?.network?.connected)
                this._requestGoogleTaskSync();
        });
        this._readGoogleData();
        this._syncGoogleControls();
        this._requestGoogleTaskSync();
        this._scheduleGoogleTaskRefresh();
        this._update();
    }

    _readGoogleData() {
        this._googleAccounts = [...(this.daemon.state.googleAccounts ?? [])];
        this._googleTaskLists = (this.daemon.state.googleTaskLists ?? []).map(list => ({...list}));
        this._googleTasks = [...(this.daemon.state.googleTasks ?? [])];
        this._googleTaskSyncStatus = [...(this.daemon.state.googleTaskSyncStatus ?? [])];
        this._googleAccountId = this.daemon.state.googleActiveAccountId || null;
        if (this._googleTaskOverrides.size) {
            const keys = new Set(this._googleTasks.map(googleTaskKey));
            for (const [key, task] of this._googleTaskOverrides) {
                if (keys.has(key))
                    this._googleTasks = this._googleTasks.map(item => googleTaskKey(item) === key ? task : item);
            }
        }
    }

    _activeGoogleAccount() {
        return activeGoogleAccount(this._googleAccounts, this._googleAccountId);
    }

    _activeGoogleLists() {
        const account = this._activeGoogleAccount();
        return this._googleTaskLists.filter(list => list.account_id === account?.id);
    }

    _selectedGoogleLists() {
        return this._activeGoogleLists().filter(list => list.selected);
    }

    _syncGoogleControls() {
        const account = this._activeGoogleAccount();
        const auth = this.daemon.state.googleAuthenticationStatus;
        const connect = showGoogleConnectAction(account, auth);
        this._connectGoogleButton.visible = connect;
        // The row goes with its button: an empty 25 px row would push the list down for nothing.
        this._connectGoogleRow.visible = connect;
        this._connectGoogleButton.label = auth?.state === 'pending'
            ? 'Cancel sign-in' : account ? 'Reconnect Google Account' : 'Connect Google Account';
        this._connectGoogleButton.accessible_name = this._connectGoogleButton.label;
        const syncStatus = this._googleTaskSyncStatus.find(item => item.account_id === account?.id);
        const syncing = syncStatus?.state === 'syncing';
        this._refreshGoogleButton.visible = true;
        this._refreshGoogleButton.reactive = Boolean(account?.connected) && !this._googleRefreshPending && !syncing;
        this._refreshButton.opacity = this._googleRefreshPending || syncing ? 130 : 255;
        const lists = this._activeGoogleLists();
        const ids = new Set(lists.map(list => list.id));
        for (const [id, button] of this._googleListButtonsById) {
            if (!ids.has(id)) {
                button.destroy();
                this._googleListButtonsById.delete(id);
            }
        }
        for (const list of this._activeGoogleLists()) {
            let button = this._googleListButtonsById.get(list.id);
            if (!button) {
                button = new St.Button({style_class: 'isle-button-flat', can_focus: true, toggle_mode: true});
                button.connect('clicked', () => this._selectGoogleList(list.id));
                this._googleListButtonsById.set(list.id, button);
                this._googleListButtons.add_child(button);
            }
            button.label = list.title;
            button.checked = list.selected;
            button.reactive = Boolean(account?.connected) && !this._googleListOperationPending;
        }
        const connected = Boolean(account?.connected);
        this._googleListRow.visible = connected;
        this._googleListScroll.visible = lists.length > 0;
        this._listMenuButton.visible = connected;
        this._listMenuButton.reactive = connected && !this._googleListOperationPending;
        this._newListMenuItem.setSensitive(connected && !this._googleListOperationPending);
        this._renameListMenuItem.setSensitive(
            connected && Boolean(this._activeGoogleLists().find(item => item.selected)) &&
            !this._googleListOperationPending);
        this._deleteListMenuItem.setSensitive(
            connected && Boolean(this._activeGoogleLists().find(item => item.selected)) &&
            !this._googleListOperationPending);
        this._addButton.reactive = Boolean(account?.connected && this._selectedGoogleLists().length) &&
            !this._googleMutations.size;
        this._syncGoogleStatus();
    }

    _syncGoogleStatus() {
        const auth = this.daemon.state.googleAuthenticationStatus;
        if (auth?.state === 'pending') {
            this._googleStatus.text = 'Waiting for Google authorization…';
            this._googleStatus.visible = true;
            return;
        }
        if (auth?.state === 'failed' || auth?.state === 'cancelled') {
            this._googleStatus.text = auth.message || 'Google authorization did not complete.';
            this._googleStatus.visible = true;
            return;
        }
        const account = this._activeGoogleAccount();
        let message = '';
        if (!account) {
            message = 'No Google account is connected.';
        } else if (!account.connected) {
            message = 'Google is disconnected; cached tasks are still available.';
        } else if (this.daemon.state.system?.network?.connected === false) {
            message = 'Offline; showing cached Google Tasks.';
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

    /** isled's refusal, or that it is not running at all: never success for a call nobody answered. */
    _googleFailure(outcome) {
        if (outcome?.unavailable)
            return 'Isle’s background service is not running.';
        return outcome?.error ?? null;
    }

    _requestGoogleTaskSync(force = false) {
        const account = this._activeGoogleAccount();
        const status = this._googleTaskSyncStatus.find(item => item.account_id === account?.id);
        if (this._googleRefreshPending || status?.state === 'syncing' || !account?.connected)
            return;
        this._googleRefreshPending = true;
        this._syncGoogleControls();
        if (force)
            this._googleRetryMs = 60 * 1000;
        this.daemon.attempt('google', 'RefreshTasks').then(outcome => {
            this._googleRefreshPending = false;
            if (this._destroyed)
                return;
            const error = this._googleFailure(outcome);
            if (error)
                this._setGoogleMessage(error);
            this._syncGoogleControls();
        });
    }

    _scheduleGoogleTaskRefresh(delay = 15 * 60 * 1000) {
        this.later('google-task-refresh', delay, () => {
            this._requestGoogleTaskSync();
            this._scheduleGoogleTaskRefresh();
        }, {keep: true});
    }

    _googleSyncChanged() {
        this._readGoogleData();
        this._syncGoogleControls();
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
        this.cancel('reveal-new');
        this._googleEditing = null;
        this._googleComposerParentId = '';
        this._entry.text = '';
        this._googleNotes.text = '';
        this._googleDue.text = '';
        this._googleAction.label = 'Add task';
        this._googleCancel.visible = false;
        this._googleDetails.visible = false;
        this._parentSelector.visible = false;
        this._newRow.visible = false;
        this._empty.visible = this._openList.get_n_children() === 0 && !this._completedList.visible;
        this._setGoogleMessage('');
        this._entry.hint_text = 'New task';
        // Focus may be in any composer field, not just the title.
        if ([this._entry, this._googleNotes, this._googleDue]
            .some(entry => entry.clutter_text.has_key_focus()))
            this.emit('request-keyboard', false);
    }

    _editGoogleTask(task) {
        if (!this._activeGoogleAccount()?.connected)
            return;
        this._googleEditing = task;
        this._googleComposerParentId = '';
        if (this._newRow.get_parent() !== this._list)
            this._list.insert_child_at_index(this._newRow, 0);
        else if (this._list.get_children().indexOf(this._newRow) !== 0)
            this._list.set_child_at_index(this._newRow, 0);
        this._newRow.visible = true;
        this._googleDetails.visible = true;
        this._parentSelector.visible = false;
        this._empty.visible = false;
        this._entry.text = task.title;
        this._googleNotes.text = task.notes ?? '';
        this._googleDue.text = task.due_date ?? '';
        this._googleAction.label = 'Save task';
        this._googleCancel.visible = true;
        this._entry.grab_key_focus();
        this._entry.clutter_text.set_selection(0, -1);
    }

    async _saveGoogleTask() {
        if (this._googleFormSaving)
            return;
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
            this._setGoogleMessage('Google is disconnected. Changes are not sent until it reconnects.');
            return;
        }
        const list = this._googleEditing ? null :
            (this._selectedGoogleLists().find(item => item.id === this._googleTargetListId) ??
                this._selectedGoogleLists()[0]);
        if (!this._googleEditing && !list) {
            this._setGoogleMessage('Select a Google task list first.');
            return;
        }
        this._googleFormSaving = true;
        this._googleAction.reactive = false;
        let error;
        let claimedKey = null;
        try {
            if (this._googleEditing) {
                const task = this._googleEditing;
                const key = googleTaskKey(task);
                if (this._googleMutations.has(key))
                    return;
                claimedKey = key;
                this._googleMutations.add(key);
                this._googleTaskOverrides.set(key, {...task, title, notes: notes || null, due_date: dueDate ?? null});
                this._updateGoogle();
                error = this._googleFailure(await this.daemon.attempt(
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
                error = this._googleFailure(await this.daemon.attempt(
                    'google',
                    'CreateTask',
                    account.id,
                    list.id,
                    title,
                    notes,
                    dueDate ?? '',
                    this._googleComposerParentId));
            }
        } catch (e) {
            error = e?.message ?? String(e);
        } finally {
            if (claimedKey) {
                this._googleMutations.delete(claimedKey);
                this._googleTaskOverrides.delete(claimedKey);
            }
            if (!this._destroyed) {
                this._googleFormSaving = false;
                this._googleAction.reactive = true;
            }
        }
        if (this._destroyed)
            return;
        if (error) {
            this._readGoogleData();
            this._updateGoogle();
            this._setGoogleMessage(error);
            this._requestGoogleTaskSync(true);
            return;
        }
        this._readGoogleData();
        this._updateGoogle();
        this._resetGoogleForm();
    }

    async _selectGoogleList(listId) {
        const account = this._activeGoogleAccount();
        if (!account?.connected || this._googleListOperationPending)
            return;
        // A pending delete belongs to the list it was armed on; choosing another list drops it.
        this._disarmDeleteList();
        this._listMenu.close();
        this._googleListOperationPending = true;
        const before = this._activeGoogleLists().map(list => ({...list}));
        for (const list of this._activeGoogleLists())
            list.selected = list.id === listId;
        this._googleTargetListId = listId;
        this._syncGoogleControls();
        const error = this._googleFailure(await this.daemon.attempt(
            'google', 'SetTaskListSelected', account.id, listId, true));
        if (this._destroyed)
            return;
        this._googleListOperationPending = false;
        if (error) {
            this._googleTaskLists = this._googleTaskLists.map(list =>
                list.account_id === account.id ? before.find(old => old.id === list.id) ?? list : list);
            this._setGoogleMessage(error);
        } else {
            this._requestGoogleTaskSync(true);
        }
        this._syncGoogleControls();
        this._updateGoogle();
    }

    _openListEditor(mode) {
        if (this._googleListOperationPending)
            return;
        this._disarmDeleteList();
        this._listMenu.close();
        const list = this._activeGoogleLists().find(item => item.selected);
        if (mode === 'rename' && !list)
            return;
        this._listEditorMode = mode;
        this._listEditorEntry.text = mode === 'rename' ? list.title : '';
        this._listEditor.visible = true;
        this._listEditorEntry.grab_key_focus();
        this._listEditorEntry.clutter_text.set_selection(0, -1);
    }

    async _saveGoogleList() {
        const title = this._listEditorEntry.text.trim();
        if (!title || this._googleListOperationPending)
            return;
        const mode = this._listEditorMode;
        const selected = mode === 'rename' ? this._activeGoogleLists().find(item => item.selected) : null;
        if (mode === 'rename' && !selected)
            return;
        this._googleListOperationPending = true;
        this._syncGoogleControls();
        const outcome = mode === 'create'
            ? await this.daemon.attempt('google', 'CreateTaskList', title)
            : await this.daemon.attempt('google', 'RenameTaskList', selected.id, selected.etag ?? '', title);
        if (this._destroyed)
            return;
        this._googleListOperationPending = false;
        const error = this._googleFailure(outcome);
        if (error) {
            this._setGoogleMessage(error);
        } else {
            this._listEditor.visible = false;
            this._listEditorEntry.text = '';
            // A new list becomes the one shown, as creating it is a request to use it.
            const account = this._activeGoogleAccount();
            if (mode === 'create' && outcome.result && account) {
                this._googleTargetListId = outcome.result;
                const selectionError = this._googleFailure(await this.daemon.attempt(
                    'google', 'SetTaskListSelected', account.id, outcome.result, true));
                if (this._destroyed)
                    return;
                if (selectionError)
                    this._setGoogleMessage(selectionError);
            }
            this._requestGoogleTaskSync(true);
        }
        this._syncGoogleControls();
    }

    /** Drops a pending list-delete confirmation, including its timeout. */
    _disarmDeleteList({resetButton = true} = {}) {
        this.cancel('confirm-list-delete');
        this._deleteListArmed = false;
        if (resetButton && this._deleteListMenuItem)
            this._deleteListMenuItem.label.text = 'Delete list';
    }

    async _deleteGoogleList() {
        const selected = this._activeGoogleLists().find(item => item.selected);
        if (!selected || this._googleListOperationPending)
            return;
        if (!this._deleteListArmed) {
            this._deleteListArmed = true;
            this._deleteListMenuItem.label.text = 'Confirm delete?';
            this._syncGoogleControls();
            this._listMenu.close();
            this.later('confirm-list-delete', 4000, () => {
                this._disarmDeleteList();
                this._syncGoogleControls();
            });
            return;
        }
        this._googleListOperationPending = true;
        this._disarmDeleteList();
        this._syncGoogleControls();
        const error = this._googleFailure(await this.daemon.attempt(
            'google', 'DeleteTaskList', selected.id, selected.etag ?? ''));
        if (this._destroyed)
            return;
        this._googleListOperationPending = false;
        this._disarmDeleteList();
        if (error) {
            this._setGoogleMessage(error);
        } else {
            this._googleTargetListId = this._activeGoogleLists().find(list => list.id !== selected.id)?.id ?? null;
        }
        this._readGoogleData();
        this._syncGoogleControls();
        this._updateGoogle();
    }

    // Building

    /** "Reminders", the count of open ones, and +. */
    _buildHeader() {
        const header = new St.BoxLayout({style_class: 'isle-reminders-header'});
        this._pageTitle = label('Reminders', 'isle-reminders-title', {x_expand: true});
        header.add_child(this._pageTitle);
        this._count = label('', 'isle-reminders-count');
        header.add_child(this._count);
        this._refreshButton = iconButton('view-refresh-symbolic',
            'isle-button-round isle-button-small', () => this._requestGoogleTaskSync(true),
            {size: 12, accessibleName: 'Refresh Google Tasks'});
        this._refreshButton.y_align = Clutter.ActorAlign.CENTER;
        this._refreshGoogleButton = this._refreshButton;
        header.add_child(this._refreshButton);
        // A small round button, as the other pages' actions, on the page's right edge.
        this._addButton = iconButton('isle-plus-symbolic', 'isle-button-round isle-button-small isle-reminders-add',
            () => this._focusNew(), {size: 13, accessibleName: 'New Google task'});
        this._addButton.y_align = Clutter.ActorAlign.CENTER;
        underGear(this._addButton);
        header.add_child(this._addButton);
        return header;
    }

    _buildGoogleControls() {
        const controls = new St.BoxLayout({...VERTICAL, style: 'spacing: 3px;'});
        const row = new St.BoxLayout({style_class: 'isle-reminders-header', style: 'spacing: 4px;'});
        this._connectGoogleRow = row;
        this._connectGoogleButton = new St.Button({
            label: 'Connect Google Account',
            style_class: 'isle-button-flat',
            can_focus: true,
            visible: false,
            accessible_name: 'Connect Google Account',
        });
        this._connectGoogleButton.connect('clicked', async () => {
            const auth = this.daemon.state.googleAuthenticationStatus;
            if (auth?.state === 'pending') {
                const {error} = await this.daemon.cancelGoogleAuthentication(auth.attempt_id);
                if (error)
                    this._setGoogleMessage(error);
                return;
            }
            const account = this._activeGoogleAccount();
            const {result, error} = await this.daemon.startGoogleAuthentication(
                account && !account.connected ? account.id : null);
            if (error)
                this._setGoogleMessage(error);
            else if (!result)
                this._setGoogleMessage('The Google account manager is unavailable.');
        });
        row.add_child(this._connectGoogleButton);
        controls.add_child(row);
        this._googleListButtons = new St.BoxLayout({
            style: 'spacing: 4px;',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._googleListScroll = new St.ScrollView({
            hscrollbar_policy: St.PolicyType.NEVER,
            vscrollbar_policy: St.PolicyType.NEVER,
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
            visible: false,
        });
        this._googleListScroll.set_child(this._googleListButtons);
        // The selected list keeps the row; its few actions live behind one compact menu, not beside it.
        const listRow = new St.BoxLayout({style_class: 'isle-reminders-header', style: 'spacing: 4px;', visible: false});
        this._googleListRow = listRow;
        listRow.add_child(this._googleListScroll);
        this._listMenuButton = iconButton('view-more-symbolic', 'isle-button-flat isle-button-small',
            () => this._listMenu.toggle(), {size: 12, accessibleName: 'Task list actions'});
        listRow.add_child(this._listMenuButton);
        controls.add_child(listRow);

        this._listMenuManager = new PopupMenu.PopupMenuManager(this);
        this._listMenu = new PopupMenu.PopupMenu(this._listMenuButton, 0, St.Side.TOP);
        this._listMenuManager.addMenu(this._listMenu);
        this._newListMenuItem = new PopupMenu.PopupMenuItem('New list');
        this._newListMenuItem.connect('activate', () => this._openListEditor('create'));
        this._renameListMenuItem = new PopupMenu.PopupMenuItem('Rename list');
        this._renameListMenuItem.connect('activate', () => this._openListEditor('rename'));
        this._deleteListMenuItem = new PopupMenu.PopupMenuItem('Delete list');
        this._deleteListMenuItem.connect('activate', () => this._deleteGoogleList());
        this._listMenu.addMenuItem(this._newListMenuItem);
        this._listMenu.addMenuItem(this._renameListMenuItem);
        this._listMenu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._listMenu.addMenuItem(this._deleteListMenuItem);

        this._listEditor = new St.BoxLayout({style: 'spacing: 4px;', visible: false});
        this._listEditorEntry = new St.Entry({style_class: 'isle-reminder-field', hint_text: 'Task list name', x_expand: true});
        const saveList = new St.Button({label: 'Save', style_class: 'isle-button-flat'});
        const cancelList = new St.Button({label: 'Cancel', style_class: 'isle-button-flat'});
        saveList.connect('clicked', () => this._saveGoogleList());
        cancelList.connect('clicked', () => {
            this._listEditor.visible = false;
            this._listEditorEntry.text = '';
        });
        this._listEditorEntry.clutter_text.connect('activate', () => this._saveGoogleList());
        this._listEditorEntry.clutter_text.connect('key-press-event', (_entry, event) => {
            if (event.get_key_symbol() !== Clutter.KEY_Escape)
                return Clutter.EVENT_PROPAGATE;
            this._listEditor.visible = false;
            this._listEditorEntry.text = '';
            return Clutter.EVENT_STOP;
        });
        this._listEditor.add_child(this._listEditorEntry);
        this._listEditor.add_child(saveList);
        this._listEditor.add_child(cancelList);
        controls.add_child(this._listEditor);
        return controls;
    }

    // The composer: a faint ring and a field, where typing a title and Enter adds it.
    _buildNewRow() {
        // A ComposerRow, not a ReminderRow: this one always asks for its full natural height, so the
        // scroll view makes room for every field and none paints over the tasks or Completed header.
        const row = new ComposerRow({
            style_class: 'isle-reminder isle-reminder-new',
            x_expand: true,
            y_expand: false,
            visible: false,
        });
        row.add_child(new St.Widget({style_class: 'isle-reminder-check faint', y_align: Clutter.ActorAlign.START}));
        // The title first; notes, date, parent and actions each get their own line below it.
        const column = new St.BoxLayout({...VERTICAL, style: 'spacing: 4px;', x_expand: true});
        this._entry = new St.Entry({style_class: 'isle-reminder-field', hint_text: 'New task', can_focus: true, x_expand: true});
        const content = new St.BoxLayout({style_class: 'isle-reminder-content', x_expand: true});
        content.add_child(this._entry);
        column.add_child(content);
        this._googleDetails = new St.BoxLayout({...VERTICAL, style: 'spacing: 4px;', x_expand: true, visible: false});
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
        for (const entry of [this._googleNotes, this._googleDue]) {
            entry.clutter_text.connect('activate', () => this._add());
            entry.clutter_text.connect('key-press-event', (_text, event) => {
                if (event.get_key_symbol() !== Clutter.KEY_Escape)
                    return Clutter.EVENT_PROPAGATE;
                this._resetGoogleForm();
                return Clutter.EVENT_STOP;
            });
        }
        this._googleDetails.add_child(this._googleNotes);
        this._googleDetails.add_child(this._googleDue);
        this._parentSelector = new St.Button({
            label: 'Parent: top-level task',
            style_class: 'isle-button-flat',
            x_align: Clutter.ActorAlign.START,
            visible: false,
        });
        this._parentSelector.connect('clicked', () => this._cycleGoogleTaskParent());
        this._googleDetails.add_child(this._parentSelector);
        const actions = new St.BoxLayout({style: 'spacing: 4px;', x_expand: true});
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
            this._resetGoogleForm();
            return Clutter.EVENT_STOP;
        });
        return row;
    }

    /** The header + opens the optional-details composer for a top-level Google task. */
    _focusNew(parentId = '') {
        const account = this._activeGoogleAccount();
        if (!account?.connected || !this._selectedGoogleLists().length)
            return;
        this._googleEditing = null;
        this._googleComposerParentId = parentId;
        // The composer is always the first block in the scroll, above the open tasks and Completed.
        if (this._newRow.get_parent() !== this._list)
            this._list.insert_child_at_index(this._newRow, 0);
        else if (this._list.get_children().indexOf(this._newRow) !== 0)
            this._list.set_child_at_index(this._newRow, 0);
        this._newRow.visible = true;
        this._googleDetails.visible = true;
        this._empty.visible = false;
        this._parentSelector.visible = !this._googleEditing;
        this._syncGoogleTaskParentLabel();
        this._googleAction.label = 'Add task';
        this._googleCancel.visible = true;
        this._entry.hint_text = parentId ? 'New subtask' : 'New task';
        this._entry.text = '';
        this._googleNotes.text = '';
        this._googleDue.text = '';
        this.emit('request-keyboard', true);
        this._entry.grab_key_focus();
        this._revealComposer();
    }

    /** Scrolls the top composer into view once the list has laid out. */
    _revealComposer() {
        this.later('reveal-new', 40, () => {
            if (this._destroyed)
                return;
            this._scroll.vadjustment.ease(0, {duration: 200, mode: Clutter.AnimationMode.EASE_OUT_QUAD});
        });
    }

    /** Sends the typed title to isled. */
    async _add() {
        await this._saveGoogleTask();
    }

    /** Whether the title exceeds Google's 1024-character limit. */
    _syncLimit() {
        const over = [...this._entry.text.trim()].length - 1024;
        this._limit.visible = over > 0;
        if (over > 0)
            this._limit.text = `At most 1024 characters: ${over} too many`;
        return over > 0;
    }

    // Showing

    /** Brings the rows in line with isled's list, unless a rename or a tick is under way. */
    _update() {
        this._updateGoogle();
    }

    _updateGoogle() {
        const account = this._activeGoogleAccount();
        const selected = this._selectedGoogleLists()[0] ??
            this._activeGoogleLists().find(list => list.id === this._googleTargetListId);
        const tasks = this._googleTasks.filter(task =>
            task.account_id === account?.id && task.task_list_id === selected?.id &&
            !task.hidden && !this._googleTaskDeletions.has(googleTaskKey(task)));
        this._googleTaskSiblings = new Map();
        for (const task of tasks) {
            const siblingKey = `${task.completed}:${task.parent_id ?? ''}`;
            if (!this._googleTaskSiblings.has(siblingKey))
                this._googleTaskSiblings.set(siblingKey, []);
            this._googleTaskSiblings.get(siblingKey).push(task);
        }
        for (const siblings of this._googleTaskSiblings.values())
            siblings.sort((left, right) => (left.position ?? '').localeCompare(right.position ?? ''));
        const open = this._orderedTaskTree(tasks.filter(task => !task.completed));
        const completed = this._orderedTaskTree(tasks.filter(task => task.completed));
        this._count.text = String(open.length);
        this._completedCount = completed.length;
        this._completedLabel.text = `Completed (${completed.length})`;
        this._completedChevron.gicon = icon(this._showGoogleCompleted
            ? 'isle-chevron-down-symbolic' : 'isle-chevron-right-symbolic');
        this._completedHeader.accessible_name = `${this._showGoogleCompleted ? 'Collapse' : 'Expand'} completed tasks (${completed.length})`;
        this._completedHeader.visible = completed.length > 0;
        this._completedHeaderRow.visible = completed.length > 0;
        this._completedSection.visible = completed.length > 0;
        this._completedList.visible = this._showGoogleCompleted && completed.length > 0;
        if (!this._showGoogleCompleted)
            for (const item of completed) {
                const row = this._googleRows.get(googleTaskKey(item.task));
                if (row?.get_parent() === this._completedList)
                    row.visible = false;
            }
        this._syncGoogleRows(this._openList, open);
        if (this._showGoogleCompleted)
            this._syncGoogleRows(this._completedList, completed);
        const visibleKeys = new Set([...open, ...completed].map(item => googleTaskKey(item.task)));
        for (const [key, row] of this._googleRows) {
            if (!visibleKeys.has(key)) {
                row.destroy();
                this._googleRows.delete(key);
            }
        }
        if (this._newRow.get_parent() !== this._list)
            this._list.insert_child_at_index(this._newRow, 0);
        else if (this._list.get_children().indexOf(this._newRow) !== 0)
            this._list.set_child_at_index(this._newRow, 0);
        const available = tasks.length > 0;
        // The empty note sits over the scroll; with the completed rows open it would paint on them, so
        // it goes while they are shown, and the list's own rows say the rest.
        this._empty.visible = open.length === 0 && !this._newRow.visible && !this._completedList.visible;
        if (!account)
            this._empty.text = 'Connect a Google account to see tasks';
        else if (!this._activeGoogleLists().length)
            this._empty.text = 'No Google task lists';
        else if (!account.connected && !available)
            this._empty.text = 'No cached Google tasks';
        else if (completed.length)
            this._empty.text = 'All Google tasks done';
        else
            this._empty.text = 'No Google tasks';
        this._syncGoogleStatus();
    }

    _orderedTaskTree(tasks) {
        const byParent = new Map();
        const ids = new Set(tasks.map(task => task.id));
        for (const task of tasks) {
            const parent = ids.has(task.parent_id) ? task.parent_id : '';
            if (!byParent.has(parent))
                byParent.set(parent, []);
            byParent.get(parent).push(task);
        }
        const original = new Map(tasks.map((task, index) => [task.id, index]));
        const ordered = [];
        const visit = (parent, depth, ancestors) => {
            const siblings = byParent.get(parent) ?? [];
            siblings.sort((left, right) => {
                if (left.position && right.position)
                    return left.position.localeCompare(right.position);
                return original.get(left.id) - original.get(right.id);
            });
            for (const task of siblings) {
                if (ancestors.has(task.id))
                    continue;
                ordered.push({task, depth});
                const next = new Set(ancestors);
                next.add(task.id);
                visit(task.id, depth + 1, next);
            }
        };
        visit('', 0, new Set());
        return ordered;
    }

    _syncGoogleRows(container, entries) {
        let previous = null;
        entries.forEach(({task, depth}, index) => {
            const key = googleTaskKey(task);
            let row = this._googleRows.get(key);
            const rowKey = `${JSON.stringify(task)}:${depth}`;
            if (row && row._key !== rowKey) {
                row.destroy();
                this._googleRows.delete(key);
                row = null;
            }
            if (!row) {
                row = this._googleTaskRow(task, depth);
                row._key = rowKey;
                this._googleRows.set(key, row);
                container.insert_child_at_index(row, index);
                if (this.mapped)
                    this._arrive(row);
            } else if (row.get_parent() !== container) {
                row.get_parent()?.remove_child(row);
                container.insert_child_at_index(row, index);
            } else if (row.get_previous_sibling() !== previous) {
                if (previous)
                    container.set_child_above_sibling(row, previous);
                else
                    container.set_child_below_sibling(row, null);
            }
            row.visible = true;
            previous = row;
        });
    }

    _googleTaskRow(task, depth = 0) {
        const account = this._googleAccounts.find(item => item.id === task.account_id);
        const row = new ReminderRow({
            style_class: 'isle-reminder',
            reactive: true,
            y_expand: false,
            style: depth ? `margin-left: ${Math.min(depth, 3) * 12}px;` : '',
        });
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
            if (account?.connected)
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
        const siblings = this._googleTaskSiblings.get(`${task.completed}:${task.parent_id ?? ''}`) ?? [];
        const siblingIndex = siblings.findIndex(item => item.id === task.id);
        const move = (direction) => this._moveGoogleTask(task, siblings, siblingIndex, direction);
        for (const [labelText, direction, enabled] of [
            ['↑', -1, siblingIndex > 0],
            ['↓', 1, siblingIndex >= 0 && siblingIndex < siblings.length - 1],
        ]) {
            const button = new St.Button({
                label: labelText,
                style_class: 'isle-button-flat',
                can_focus: true,
                reactive: Boolean(account?.connected && enabled),
                accessible_name: direction < 0 ? 'Move task up' : 'Move task down',
            });
            button.connect('clicked', () => move(direction));
            content.add_child(button);
        }
        let removing = false;
        const remove = iconButton('isle-close-symbolic', 'isle-button-flat isle-reminder-remove', async () => {
            if (removing || !account?.connected || this._googleMutations.has(googleTaskKey(task)))
                return;
            removing = true;
            const key = googleTaskKey(task);
            this._googleMutations.add(key);
            this._googleTaskDeletions.add(key);
            this._updateGoogle();
            const error = this._googleFailure(await this.daemon.attempt(
                'google',
                'DeleteTask',
                task.account_id,
                task.task_list_id,
                task.id,
                task.etag ?? ''));
            if (this._destroyed)
                return;
            if (error) {
                removing = false;
                this._googleMutations.delete(key);
                this._googleTaskDeletions.delete(key);
                this._setGoogleMessage(error);
                this._requestGoogleTaskSync(true);
                this._updateGoogle();
            } else {
                this._googleMutations.delete(key);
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
        const key = googleTaskKey(task);
        if (this._googleMutations.has(key))
            return;
        this._googleMutations.add(key);
        this._googleTaskOverrides.set(key, {...task, completed});
        this._readGoogleData();
        this._updateGoogle();
        const error = this._googleFailure(await this.daemon.attempt(
            'google',
            'SetTaskCompleted',
            task.account_id,
            task.task_list_id,
            task.id,
            task.etag ?? '',
            completed));
        if (this._destroyed)
            return;
        this._googleMutations.delete(key);
        if (error) {
            this._googleTaskOverrides.delete(key);
            this._readGoogleData();
            this._setGoogleMessage(error);
            this._requestGoogleTaskSync(true);
        } else {
            this._googleTaskOverrides.delete(key);
            this._readGoogleData();
        }
        this._syncGoogleControls();
        this._updateGoogle();
    }

    async _moveGoogleTask(task, siblings, index, direction) {
        const key = googleTaskKey(task);
        const destination = index + direction;
        if (this._googleMutations.has(key) || destination < 0 || destination >= siblings.length)
            return;
        const previousIndex = direction < 0 ? destination - 1 : destination;
        const previousId = previousIndex >= 0 ? siblings[previousIndex].id : '';
        this._googleMutations.add(key);
        this._syncGoogleControls();
        const error = this._googleFailure(await this.daemon.attempt(
            'google', 'MoveTask', task.account_id, task.task_list_id, task.id,
            task.parent_id ?? '', previousId));
        if (this._destroyed)
            return;
        this._googleMutations.delete(key);
        if (error) {
            this._setGoogleMessage(error);
            this._requestGoogleTaskSync(true);
        }
        this._syncGoogleControls();
    }

    _cycleGoogleTaskParent() {
        const selected = this._selectedGoogleLists()[0];
        const candidates = this._googleTasks.filter(task =>
            task.account_id === this._googleAccountId &&
            task.task_list_id === selected?.id &&
            !task.completed &&
            task.id !== this._googleEditing?.id);
        const index = candidates.findIndex(task => task.id === this._googleComposerParentId);
        this._googleComposerParentId = index < 0 || index === candidates.length - 1
            ? ''
            : candidates[index + 1].id;
        this._syncGoogleTaskParentLabel();
    }

    _syncGoogleTaskParentLabel() {
        const parent = this._googleTasks.find(task => task.id === this._googleComposerParentId);
        this._parentSelector.label = parent
            ? `Subtask of: ${parent.title}`
            : 'Parent: top-level task';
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

    onActivate() {
        this._requestGoogleTaskSync();
        this._scheduleGoogleTaskRefresh();
        this._update();
    }

    _onPageDestroy() {
        this._disarmDeleteList({resetButton: false});
        this._listMenu.destroy();
        super._onPageDestroy();
    }

    /** Ends whatever was under way, so the list is settled next time. */
    onDeactivate() {
        this._disarmDeleteList();
        this._listMenu.close();
        if (this._newRow.visible) {
            this._resetGoogleForm();
            this.emit('request-keyboard', false);
        }
        this._listEditorMode = null;
        this._listEditor.visible = false;
    }
});
