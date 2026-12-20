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
    /** Text handed to the engine but not yet acked by the desktop. */
    private String pendingText;
    private long lastTextSeq;
    private final android.os.Handler ackTimeout = new android.os.Handler(android.os.Looper.getMainLooper());
    private Runnable ackTimeoutRun;

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentTrackpadBinding.inflate(inflater, container, false);
        // Auto-sensitivity: report this panel's density so the engine
        // normalizes gain to a constant desktop-px per screen-px.
        Native.nativeSetDensity(Math.max(0.1f,
                requireContext().getResources().getDisplayMetrics().density));

        binding.trackpad.setListener(() ->
                binding.trackpadHint.setVisibility(View.GONE));
        // Per-desktop auto-calibration input: live pad size in dp.
        binding.trackpad.setPadSizeListener((wDp, hDp) ->
                Native.nativeSetPadSize(wDp, hDp));
        // Initialize the orientation strip immediately; repeated state
        // snapshots with the same rotation are ignored by the view.
        binding.orientationIndicator.setTrackpadRotation(NativeBridge.get().state().rotation);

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
            // No live computer (or oversize): keep every character in the
            // field and say so, instead of silently clearing text that
            // never sent.
            binding.textInput.requestFocus();
            android.widget.Toast.makeText(requireContext(),
                    R.string.not_connected_keep_text, android.widget.Toast.LENGTH_LONG).show();
            return;
        }
        // Queued is not delivered: hold the text until the desktop acks
        // (state.textResultSeq changes). An older desktop that never acks
        // is covered by a 4 s timeout that assumes delivery.
        pendingText = text;
        cancelAckTimeout();
        ackTimeoutRun = () -> {
            clearFieldIfPending(text);
            pendingText = null;
        };
        ackTimeout.postDelayed(ackTimeoutRun, 4000);
    }

    private void cancelAckTimeout() {
        if (ackTimeoutRun != null) {
            ackTimeout.removeCallbacks(ackTimeoutRun);
            ackTimeoutRun = null;
        }
    }

    /** Clear the field only if it still holds the acked text. */
    private void clearFieldIfPending(String expected) {
        if (binding == null || pendingText == null) {
            return;
        }
        if (binding.textInput.getText() != null
                && expected.contentEquals(binding.textInput.getText())) {
            binding.textInput.setText("");
            // Give the trackpad its space back: the keyboard is not needed
            // once the text is confirmed on the desktop.
            binding.textInput.clearFocus();
            InputMethodManager imm = (InputMethodManager) requireContext()
                    .getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.hideSoftInputFromWindow(binding.textInput.getWindowToken(), 0);
            }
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
        // Typed-text delivery verdict: clear only on confirmed inject;
        // on failure the text stays in the field with a retry toast.
        if (state.textResultSeq != lastTextSeq) {
            lastTextSeq = state.textResultSeq;
            if (pendingText != null) {
                String sent = pendingText;
                if (state.textOk) {
                    clearFieldIfPending(sent);
                }
                pendingText = null;
                cancelAckTimeout();
                if (!state.textOk) {
                    android.widget.Toast.makeText(requireContext(),
                            R.string.text_not_delivered, android.widget.Toast.LENGTH_LONG).show();
                    binding.textInput.requestFocus();
                }
            }
        }
        binding.orientationIndicator.setTrackpadRotation(state.rotation);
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
