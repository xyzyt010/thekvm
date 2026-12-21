package dev.thekvm.app;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/** Immutable snapshot of the engine state, parsed from the JSON the core emits. */
public final class AppState {

    public final String phase;
    public final String status;
    public final String connectedName;
    public final boolean reconnecting;
    public final String activeFingerprint;
    public final List<Device> devices;
    public final List<Device> remembered;
    /** Live sessions in connection order; fingerprint of the driven one is activeFingerprint. */
    public final List<Device> connected;
    public final float pointerSpeed;
    public final float scrollSpeed;
    public final boolean naturalScroll;
    /** Trackpad orientation: 0 = portrait (vertical), 1 = landscape (90°). */
    public final int rotation;
    public final boolean pasteMode;
    /** Typed-text ack: seq changes once per desktop verdict. */
    public final long textResultSeq;
    public final boolean textOk;

    private AppState(String phase, String status, String connectedName, boolean reconnecting,
                     String activeFingerprint, List<Device> devices, List<Device> remembered,
                     List<Device> connected,
                     float pointerSpeed, float scrollSpeed, boolean naturalScroll, int rotation,
                     boolean pasteMode, long textResultSeq, boolean textOk) {
        this.phase = phase;
        this.status = status;
        this.connectedName = connectedName;
        this.reconnecting = reconnecting;
        this.activeFingerprint = activeFingerprint;
        this.devices = devices;
        this.remembered = remembered;
        this.connected = connected;
        this.pointerSpeed = pointerSpeed;
        this.scrollSpeed = scrollSpeed;
        this.naturalScroll = naturalScroll;
        this.rotation = rotation;
        this.pasteMode = pasteMode;
        this.textResultSeq = textResultSeq;
        this.textOk = textOk;
    }

    public static AppState empty() {
        return withStatus("Starting…");
    }

    public static AppState withStatus(String status) {
        return new AppState("devices", status, "", false, "",
                Collections.emptyList(), Collections.emptyList(), Collections.emptyList(),
                1.4f, 1.0f, true, 0, false, 0L, false);
    }

    public static AppState fromJson(String json) {
        try {
            JSONObject root = new JSONObject(json);
            List<Device> devices = parseDevices(root.optJSONArray("devices"), true);
            List<Device> remembered = parseDevices(root.optJSONArray("remembered"), false);
            List<Device> connected = parseDevices(root.optJSONArray("connected"), true);
            JSONObject settings = root.optJSONObject("settings");
            float pointer = 1.4f;
            float scroll = 1.0f;
            boolean natural = true;
            int rotation = 0;
            boolean paste = false;
            if (settings != null) {
                pointer = (float) settings.optDouble("pointer_speed", 1.4);
                scroll = (float) settings.optDouble("scroll_speed", 1.0);
                natural = settings.optBoolean("natural_scroll", true);
                rotation = settings.optInt("rotation", 0);
                paste = settings.optBoolean("paste_mode", false);
            }
            return new AppState(
                    root.optString("phase", "devices"),
                    root.optString("status", ""),
                    root.optString("connected_name", ""),
                    root.optBoolean("reconnecting", false),
                    root.optString("active", ""),
                    devices,
                    remembered,
                    connected,
                    pointer,
                    scroll,
                    natural,
                    rotation,
                    paste,
                    root.optLong("text_result_seq", 0L),
                    root.optBoolean("text_ok", false));
        } catch (Exception error) {
            return empty();
        }
    }

    private static List<Device> parseDevices(JSONArray array, boolean withAddress) {
        List<Device> out = new ArrayList<>();
        if (array == null) {
            return out;
        }
        for (int i = 0; i < array.length(); i++) {
            JSONObject item = array.optJSONObject(i);
            if (item == null) {
                continue;
            }
            out.add(new Device(
                    item.optString("name", ""),
                    withAddress ? item.optString("address", "") : "",
                    item.optString("fingerprint", ""),
                    item.optBoolean("known", true),
                    item.optBoolean("connected", false),
                    withAddress ? "" : item.optString("address", "")));
        }
        return out;
    }

    /** The discovered list plus remembered computers that are not in it. */
    public List<Device> allDevices() {
        List<Device> out = new ArrayList<>(devices);
        for (Device rememberedDevice : remembered) {
            boolean present = false;
            for (Device device : devices) {
                if (device.fingerprint.equals(rememberedDevice.fingerprint)) {
                    present = true;
                    break;
                }
            }
            if (!present) {
                out.add(rememberedDevice);
            }
        }
        return out;
    }
}
