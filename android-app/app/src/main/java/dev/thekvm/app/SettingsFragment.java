package dev.thekvm.app;

import android.content.pm.PackageManager;
import android.os.Bundle;
import android.view.LayoutInflater;
import android.view.View;
import android.view.ViewGroup;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.fragment.app.Fragment;

import dev.thekvm.app.databinding.FragmentSettingsBinding;

/** Feel settings, persisted by the engine and re-applied live. */
public class SettingsFragment extends Fragment implements NativeBridge.Listener {

    private FragmentSettingsBinding binding;
    private boolean updating;

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentSettingsBinding.inflate(inflater, container, false);

        binding.pointerSlider.addOnChangeListener((slider, value, fromUser) -> {
            binding.pointerValue.setText(formatGain(value));
            if (fromUser) {
                Native.nativeSetPointerSpeed(value);
            }
        });
        binding.scrollSlider.addOnChangeListener((slider, value, fromUser) -> {
            binding.scrollValue.setText(formatGain(value));
            if (fromUser) {
                Native.nativeSetScrollSpeed(value);
            }
        });
        binding.naturalSwitch.setOnCheckedChangeListener((buttonView, isChecked) -> {
            if (!updating) {
                Native.nativeSetNaturalScroll(isChecked);
            }
        });
        binding.pasteSwitch.setOnCheckedChangeListener((buttonView, isChecked) -> {
            if (!updating) {
                Native.nativeSetPasteMode(isChecked);
            }
        });
        binding.rotateButton.setOnClickListener(v -> Native.nativeCycleRotation());

        try {
            String version = requireContext().getPackageManager()
                    .getPackageInfo(requireContext().getPackageName(), 0).versionName;
            binding.aboutVersion.setText(getString(R.string.settings_version, version));
        } catch (PackageManager.NameNotFoundException ignored) {
            binding.aboutVersion.setText(R.string.app_name);
        }
        return binding.getRoot();
    }

    private static String formatGain(float value) {
        return String.format(java.util.Locale.US, "%.1f×", value);
    }

    @Override
    public void onResume() {
        super.onResume();
        NativeBridge.get().addListener(this);
    }

    @Override
    public void onPause() {
        NativeBridge.get().removeListener(this);
        super.onPause();
    }

    @Override
    public void onState(AppState state) {
        if (binding == null) {
            return;
        }
        updating = true;
        binding.pointerSlider.setValue(clamp(state.pointerSpeed));
        binding.scrollSlider.setValue(clamp(state.scrollSpeed));
        binding.pointerValue.setText(formatGain(state.pointerSpeed));
        binding.scrollValue.setText(formatGain(state.scrollSpeed));
        binding.naturalSwitch.setChecked(state.naturalScroll);
        binding.pasteSwitch.setChecked(state.pasteMode);
        updating = false;
    }

    private static float clamp(float value) {
        return Math.max(0.4f, Math.min(4.0f, value));
    }
}
