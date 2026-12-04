package dev.thekvm.app;

import android.os.Bundle;
import android.view.LayoutInflater;
import android.view.View;
import android.view.ViewGroup;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.fragment.app.Fragment;
import androidx.recyclerview.widget.LinearLayoutManager;

import com.google.android.material.dialog.MaterialAlertDialogBuilder;

import dev.thekvm.app.databinding.DialogAddBinding;
import dev.thekvm.app.databinding.FragmentDevicesBinding;

/** Lists nearby and remembered computers, and starts a connection. */
public class DevicesFragment extends Fragment implements NativeBridge.Listener,
        DeviceAdapter.Callbacks {

    private FragmentDevicesBinding binding;
    private DeviceAdapter adapter;

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentDevicesBinding.inflate(inflater, container, false);
        String controllerAddress = LanAddress.ipv4();
        if (controllerAddress.isEmpty()) {
            binding.controllerAddress.setVisibility(View.GONE);
        } else {
            binding.controllerAddress.setText(
                    getString(R.string.controller_address, controllerAddress));
        }
        adapter = new DeviceAdapter(this);
        binding.deviceList.setLayoutManager(new LinearLayoutManager(requireContext()));
        binding.deviceList.setAdapter(adapter);
        binding.addAddress.setOnClickListener(v -> showAddDialog());
        return binding.getRoot();
    }

    @Override
    public void onStart() {
        super.onStart();
        NativeBridge.get().addListener(this);
    }

    @Override
    public void onStop() {
        NativeBridge.get().removeListener(this);
        super.onStop();
    }

    @Override
    public void onState(AppState state) {
        if (binding == null) {
            return;
        }
        binding.status.setText(state.status);
        adapter.submit(state.allDevices());
        boolean empty = state.allDevices().isEmpty();
        binding.emptyState.setVisibility(empty ? View.VISIBLE : View.GONE);
        binding.deviceList.setVisibility(empty ? View.GONE : View.VISIBLE);
    }

    @Override
    public void onConnect(Device device) {
        if (device.connected) {
            Native.nativeSwitch(device.fingerprint);
            return;
        }
        Native.nativeConnect(device.address, device.fingerprint, device.name, device.known);
    }

    @Override
    public void onForget(Device device) {
        new MaterialAlertDialogBuilder(requireContext())
                .setTitle(device.name)
                .setMessage("Forget this pairing? It will not auto-connect again.")
                .setNegativeButton(R.string.cancel, null)
                .setPositiveButton(R.string.forget, (dialog, which) ->
                        Native.nativeForget(device.fingerprint))
                .show();
    }

    private void showAddDialog() {
        DialogAddBinding dialog = DialogAddBinding.inflate(getLayoutInflater());
        new MaterialAlertDialogBuilder(requireContext())
                .setTitle(R.string.add_address)
                .setView(dialog.getRoot())
                .setNegativeButton(R.string.cancel, null)
                .setPositiveButton(R.string.connect, (d, which) -> {
                    String address = dialog.addressInput.getText() == null
                            ? "" : dialog.addressInput.getText().toString().trim();
                    if (!address.isEmpty()) {
                        Native.nativeConnect(address, "", "", false);
                    }
                })
                .show();
    }
}
