package dev.thekvm.app;

import android.content.res.ColorStateList;
import android.graphics.Color;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.LayoutInflater;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.content.Context;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.fragment.app.Fragment;

import dev.thekvm.app.databinding.FragmentTrackpadBinding;

/** The live trackpad: status header, gesture surface, click/type controls. */
public class TrackpadFragment extends Fragment implements NativeBridge.Listener {

    private FragmentTrackpadBinding binding;

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentTrackpadBinding.inflate(inflater, container, false);

        binding.trackpad.setListener(() ->
                binding.trackpadHint.setVisibility(View.GONE));

        binding.leftClick.setOnClickListener(v -> Native.nativeClick(0));
        binding.rightClick.setOnClickListener(v -> Native.nativeClick(1));
        binding.rotate.setOnClickListener(v -> Native.nativeCycleRotation());
        binding.disconnect.setOnClickListener(v -> Native.nativeStop(""));
        // Crossing to another connected computer: the same engine path
        // as the two-finger sideways swipe, as explicit buttons.
        binding.prevComputer.setOnClickListener(v -> Native.nativeSwitchNext(-1));
        binding.nextComputer.setOnClickListener(v -> Native.nativeSwitchNext(1));

        binding.send.setOnClickListener(v -> sendText());
        binding.textInput.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_SEND
                    || (event != null && event.getKeyCode() == KeyEvent.KEYCODE_ENTER)) {
                sendText();
                return true;
            }
            return false;
        });
        return binding.getRoot();
    }

    private void sendText() {
        if (binding.textInput.getText() == null) {
            return;
        }
        String text = binding.textInput.getText().toString();
        if (text.isEmpty()) {
            return;
        }
        if (!Native.nativeSendText(text)) {
            // No live computer: keep every character in the field and say
            // so, instead of silently clearing text that never sent.
            binding.textInput.requestFocus();
            android.widget.Toast.makeText(requireContext(),
                    R.string.not_connected_keep_text, android.widget.Toast.LENGTH_LONG).show();
            return;
        }
        binding.textInput.setText("");
        // Give the trackpad its space back: the keyboard is not needed
        // once the text is on the wire.
        binding.textInput.clearFocus();
        InputMethodManager imm = (InputMethodManager) requireContext()
                .getSystemService(Context.INPUT_METHOD_SERVICE);
        if (imm != null) {
            imm.hideSoftInputFromWindow(binding.textInput.getWindowToken(), 0);
        }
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
        binding.connectedName.setText(
                state.connectedName.isEmpty() ? getString(R.string.nav_trackpad) : state.connectedName);
        String status = state.status;
        if (state.connected.size() > 1) {
            status = status + " · " + state.connected.size() + " computers — swipe sideways with two fingers to cross";
        }
        binding.trackpadStatus.setText(status);
        boolean multi = state.connected.size() > 1;
        binding.prevComputer.setEnabled(multi);
        binding.nextComputer.setEnabled(multi);
        int dot = state.reconnecting
                ? Color.parseColor("#FACC15")
                : Color.parseColor("#22C55E");
        binding.dot.setBackgroundTintList(ColorStateList.valueOf(dot));
    }
}
