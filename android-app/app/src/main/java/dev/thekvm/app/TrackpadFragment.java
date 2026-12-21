package dev.thekvm.app;

import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Color;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.LayoutInflater;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.Toast;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.fragment.app.Fragment;

import dev.thekvm.app.databinding.FragmentTrackpadBinding;

/** The live trackpad: thin device header, gesture surface, compact type bar. */
public class TrackpadFragment extends Fragment implements NativeBridge.Listener {

    private FragmentTrackpadBinding binding;
    /** Text handed to the engine but not yet acked by the desktop. */
    private String pendingText;
    private long lastTextSeq;
    private final android.os.Handler ackTimeout = new android.os.Handler(android.os.Looper.getMainLooper());
    private Runnable ackTimeoutRun;

    private float headerDownX;
    private float headerDownY;
    private String lastActiveFingerprint = "";
    private static boolean hintDismissed;

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentTrackpadBinding.inflate(inflater, container, false);
        // Auto-sensitivity: report this panel's density so the engine
        // normalizes gain to a constant desktop-px per screen-px.
        Native.nativeSetDensity(Math.max(0.1f,
                requireContext().getResources().getDisplayMetrics().density));

        binding.trackpad.setListener(() -> {
            hintDismissed = true;
            binding.trackpadHint.setVisibility(View.GONE);
        });
        if (hintDismissed) {
            binding.trackpadHint.setVisibility(View.GONE);
        }
        // Per-desktop auto-calibration input: live pad size in dp.
        binding.trackpad.setPadSizeListener((wDp, hDp) ->
                Native.nativeSetPadSize(wDp, hDp));
        // Initialize the orientation illustration; it animates across the
        // Activity recreation that follows a screen-orientation change.
        binding.orientationIndicator.setTrackpadRotation(NativeBridge.get().state().rotation);

        binding.rotate.setOnClickListener(v -> MainActivity.toggleTrackpadRotation());
        binding.disconnect.setOnClickListener(v -> Native.nativeStop(""));
        setupHeaderSwipe();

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

    /** Swipe sideways anywhere on the device header to switch computers. */
    private void setupHeaderSwipe() {
        final float threshold = 44f * getResources().getDisplayMetrics().density;
        binding.headerCard.setOnTouchListener((v, event) -> {
            switch (event.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    headerDownX = event.getRawX();
                    headerDownY = event.getRawY();
                    return true;
                case MotionEvent.ACTION_UP: {
                    float dx = event.getRawX() - headerDownX;
                    float dy = event.getRawY() - headerDownY;
                    if (Math.abs(dx) >= threshold
                            && Math.abs(dx) > Math.abs(dy) * 1.4f) {
                        Native.nativeSwitchNext(dx < 0f ? 1 : -1);
                    }
                    return true;
                }
                case MotionEvent.ACTION_CANCEL:
                    return true;
                default:
                    return true;
            }
        });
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
            Toast.makeText(requireContext(),
                    R.string.not_connected_keep_text, Toast.LENGTH_LONG).show();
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
                    Toast.makeText(requireContext(),
                            R.string.text_not_delivered, Toast.LENGTH_LONG).show();
                    binding.textInput.requestFocus();
                }
            }
        }
        binding.orientationIndicator.setTrackpadRotation(state.rotation);
        String name = state.connectedName.isEmpty()
                ? getString(R.string.nav_trackpad)
                : state.connectedName;
        boolean activeChanged = !lastActiveFingerprint.isEmpty()
                && !state.activeFingerprint.isEmpty()
                && !state.activeFingerprint.equals(lastActiveFingerprint);
        if (activeChanged) {
            int n = state.connected.size();
            int oldIndex = -1;
            int newIndex = -1;
            for (int i = 0; i < n; i++) {
                Device device = state.connected.get(i);
                if (device.fingerprint.equals(lastActiveFingerprint)) {
                    oldIndex = i;
                }
                if (device.fingerprint.equals(state.activeFingerprint)) {
                    newIndex = i;
                }
            }
            int direction = 1;
            if (oldIndex >= 0 && newIndex >= 0 && n > 0) {
                direction = (((newIndex - oldIndex + n) % n) == 1) ? 1 : -1;
            }
            float shift = 28f * getResources().getDisplayMetrics().density * direction;
            binding.connectedName.animate().cancel();
            binding.connectedName.setTranslationX(shift);
            binding.connectedName.setAlpha(0.25f);
            binding.connectedName.setText(name);
            binding.connectedName.animate()
                    .translationX(0f)
                    .alpha(1f)
                    .setDuration(170)
                    .start();
        } else {
            binding.connectedName.setText(name);
        }
        if (!state.activeFingerprint.isEmpty()) {
            lastActiveFingerprint = state.activeFingerprint;
        }
        String status;
        if (state.reconnecting) {
            status = "Reconnecting…";
        } else if (state.connected.size() > 1) {
            status = "Live · " + state.connected.size()
                    + " computers · swipe top bar to switch";
        } else {
            status = "Live · connected";
        }
        binding.trackpadStatus.setText(status);
        int dot = state.reconnecting
                ? Color.parseColor("#FACC15")
                : Color.parseColor("#22C55E");
        binding.dot.setBackgroundTintList(ColorStateList.valueOf(dot));
    }
}
