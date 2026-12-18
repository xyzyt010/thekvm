package dev.thekvm.app;

import android.os.Bundle;

import androidx.annotation.NonNull;
import androidx.appcompat.app.AppCompatActivity;
import androidx.fragment.app.Fragment;

import dev.thekvm.app.databinding.ActivityMainBinding;

/**
 * Hosts the three screens behind a Material 3 bottom bar. It follows the
 * engine's phase on every transition, so finishing a connection drops the user
 * straight onto the trackpad, and disconnecting returns them to Devices — but
 * it never yanks them back while they are deliberately on another tab.
 */
public class MainActivity extends AppCompatActivity implements NativeBridge.Listener {

    private ActivityMainBinding binding;
    private String lastPhase = null;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        // Drop the starting/splash theme before any view is inflated.
        setTheme(R.style.Theme_TheKVM);
        super.onCreate(savedInstanceState);
        binding = ActivityMainBinding.inflate(getLayoutInflater());
        setContentView(binding.getRoot());

        binding.bottomNav.setOnItemSelectedListener(item -> {
            int id = item.getItemId();
            if (id == R.id.nav_trackpad) {
                show(new TrackpadFragment());
            } else if (id == R.id.nav_watch) {
                show(new WatchFragment());
            } else if (id == R.id.nav_settings) {
                show(new SettingsFragment());
            } else {
                show(new DevicesFragment());
            }
            return true;
        });

        binding.bottomNav.setSelectedItemId(R.id.nav_devices);
        // setSelectedItemId normally runs the listener, but if the menu already
        // considers Devices selected it can be skipped. Make sure the host is
        // never left empty (which would look like a stuck dark/blank screen).
        getSupportFragmentManager().executePendingTransactions();
        if (getSupportFragmentManager().findFragmentById(R.id.nav_host) == null) {
            show(new DevicesFragment());
        }
    }

    private void show(@NonNull Fragment fragment) {
        getSupportFragmentManager()
                .beginTransaction()
                .replace(R.id.nav_host, fragment)
                .commit();
    }

    @Override
    protected void onStart() {
        super.onStart();
        NativeBridge.get().addListener(this);
    }

    @Override
    protected void onStop() {
        NativeBridge.get().removeListener(this);
        super.onStop();
    }

    @Override
    public void onState(AppState state) {
        if (state.phase.equals(lastPhase)) {
            return;
        }
        lastPhase = state.phase;
        int wanted;
        if ("control".equals(state.phase)) {
            wanted = R.id.nav_trackpad;
        } else if ("settings".equals(state.phase)) {
            wanted = R.id.nav_settings;
        } else {
            wanted = R.id.nav_devices;
        }
        if (binding.bottomNav.getSelectedItemId() != wanted) {
            binding.bottomNav.setSelectedItemId(wanted);
        }
        // While driving, the labeled bottom bar is pure height theft
        // (~70dp of trackpad). Hide it in control phase; it returns on
        // every other screen. Navigation back is via disconnect/system.
        binding.bottomNav.setVisibility(
                "control".equals(state.phase) ? android.view.View.GONE : android.view.View.VISIBLE);
    }
}
