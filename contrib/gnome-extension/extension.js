import Cairo from 'cairo';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const DBUS_PATH = '/org/freefall/Overlay';
// Wayland app_id of the floating control bar window.
const BAR_APP_ID = 'freefall-bar';
const DBUS_IFACE = `
<node>
  <interface name="org.freefall.Overlay">
    <method name="Version">
      <arg type="u" direction="out" name="version"/>
    </method>
    <method name="SetMonitor">
      <arg type="i" direction="in" name="x"/>
      <arg type="i" direction="in" name="y"/>
      <arg type="i" direction="in" name="width"/>
      <arg type="i" direction="in" name="height"/>
    </method>
    <method name="SetPng">
      <arg type="s" direction="in" name="path"/>
    </method>
    <method name="Clear"/>
  </interface>
</node>`;

export default class FreefallOverlayExtension extends Extension {
    enable() {
        this._surface = null;
        this._area = new St.DrawingArea({
            reactive: false,
            visible: false,
        });
        this._area.connect('repaint', area => {
            const cr = area.get_context();
            try {
                cr.setOperator(Cairo.Operator.CLEAR);
                cr.paint();
                if (this._surface) {
                    const [aw, ah] = area.get_surface_size();
                    const sw = this._surface.getWidth();
                    const sh = this._surface.getHeight();
                    if (sw > 0 && sh > 0 && aw > 0 && ah > 0) {
                        cr.setOperator(Cairo.Operator.OVER);
                        cr.scale(aw / sw, ah / sh);
                        cr.setSourceSurface(this._surface, 0, 0);
                        cr.paint();
                    }
                }
            } finally {
                cr.$dispose();
            }
        });
        this._applyPrimaryGeometry();
        Main.uiGroup.add_child(this._area);

        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_IFACE, this);
        this._dbus.export(Gio.DBus.session, DBUS_PATH);

        // Wayland clients cannot ask Mutter to keep a window above others or
        // show it on every workspace, so the extension pins the bar instead.
        this._watched = new Map();
        this._pinned = new Set();
        this._windowCreatedId = global.display.connect(
            'window-created', (_display, win) => this._watchWindow(win));
        for (const actor of global.get_window_actors())
            this._watchWindow(actor.meta_window);
    }

    _watchWindow(win) {
        if (!win || this._watched.has(win) ||
            win.get_client_type() !== Meta.WindowClientType.WAYLAND ||
            win.is_override_redirect() ||
            win.get_window_type() !== Meta.WindowType.NORMAL)
            return;
        const unmanagedId = win.connect('unmanaged', () => this._unwatchWindow(win));
        const ids = {unmanagedId, wmClassId: 0};
        this._watched.set(win, ids);
        if (!this._pinIfBar(win)) {
            // The app_id can arrive after the window is created.
            ids.wmClassId = win.connect('notify::wm-class', () => {
                if (this._pinIfBar(win) && ids.wmClassId) {
                    win.disconnect(ids.wmClassId);
                    ids.wmClassId = 0;
                }
            });
        }
    }

    _unwatchWindow(win) {
        const ids = this._watched?.get(win);
        if (ids) {
            if (ids.wmClassId)
                win.disconnect(ids.wmClassId);
            if (ids.unmanagedId)
                win.disconnect(ids.unmanagedId);
            this._watched.delete(win);
        }
        this._pinned?.delete(win);
    }

    _pinIfBar(win) {
        if (this._pinned.has(win))
            return true;
        if (win.get_wm_class() !== BAR_APP_ID &&
            win.get_wm_class_instance() !== BAR_APP_ID)
            return false;
        win.make_above();
        win.stick();
        this._pinned.add(win);
        return true;
    }

    disable() {
        if (this._windowCreatedId) {
            global.display.disconnect(this._windowCreatedId);
            this._windowCreatedId = 0;
        }
        if (this._watched) {
            for (const win of this._pinned) {
                win.unmake_above();
                win.unstick();
            }
            for (const win of [...this._watched.keys()])
                this._unwatchWindow(win);
            this._watched = null;
            this._pinned = null;
        }
        if (this._dbus) {
            this._dbus.flush();
            this._dbus.unexport();
            this._dbus = null;
        }
        this._surface = null;
        if (this._area) {
            Main.uiGroup.remove_child(this._area);
            this._area.destroy();
            this._area = null;
        }
    }

    _applyPrimaryGeometry() {
        const monitor = Main.layoutManager.primaryMonitor;
        if (monitor && this._area) {
            this._area.set_position(monitor.x, monitor.y);
            this._area.set_size(monitor.width, monitor.height);
        }
    }

    Version() {
        return 1;
    }

    SetMonitor(x, y, width, height) {
        if (!this._area)
            return;
        if (width > 0 && height > 0) {
            this._area.set_position(x, y);
            this._area.set_size(width, height);
        } else {
            this._applyPrimaryGeometry();
        }
    }

    SetPng(path) {
        if (!this._area)
            return;
        // GJS throws on load errors and does not expose cairo_surface_status().
        this._surface = Cairo.ImageSurface.createFromPNG(path);
        this._area.show();
        this._area.queue_repaint();
    }

    Clear() {
        this._surface = null;
        if (this._area) {
            this._area.hide();
            this._area.queue_repaint();
        }
    }
}
