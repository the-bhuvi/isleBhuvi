// SPDX-License-Identifier: GPL-3.0-or-later

import GObject from 'gi://GObject';

/** Adds the fork namespace while preserving each class's existing GObject options. */
export function registerBhuviClass(GTypeName, optionsOrClass, maybeClass) {
    const options = typeof optionsOrClass === 'function' ? {} : optionsOrClass;
    const klass = typeof optionsOrClass === 'function' ? optionsOrClass : maybeClass;
    return GObject.registerClass({...options, GTypeName}, klass);
}
