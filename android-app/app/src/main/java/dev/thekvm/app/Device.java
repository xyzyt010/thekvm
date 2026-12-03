package dev.thekvm.app;

/** One computer in the Devices list. */
public final class Device {

    public final String name;
    public final String address;
    public final String fingerprint;
    public final boolean known;
    public final boolean connected;

    public Device(String name, String address, String fingerprint, boolean known, boolean connected) {
        this.name = name;
        this.address = address;
        this.fingerprint = fingerprint;
        this.known = known;
        this.connected = connected;
    }

    /** Remembered but not currently discoverable: no live address to dial. */
    public boolean isOffline() {
        return address == null || address.isEmpty();
    }
}
