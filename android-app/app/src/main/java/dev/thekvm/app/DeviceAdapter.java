package dev.thekvm.app;

import android.content.res.ColorStateList;
import android.graphics.Color;
import android.view.LayoutInflater;
import android.view.ViewGroup;

import androidx.annotation.NonNull;
import androidx.recyclerview.widget.RecyclerView;

import java.util.ArrayList;
import java.util.List;

import dev.thekvm.app.databinding.ItemDeviceBinding;

/** Renders the discovered + remembered computers with a live status dot. */
public final class DeviceAdapter extends RecyclerView.Adapter<DeviceAdapter.Holder> {

    public interface Callbacks {
        void onConnect(Device device);

        void onForget(Device device);
    }

    private final Callbacks callbacks;
    private final List<Device> items = new ArrayList<>();

    public DeviceAdapter(Callbacks callbacks) {
        this.callbacks = callbacks;
    }

    public void submit(List<Device> devices) {
        items.clear();
        items.addAll(devices);
        notifyDataSetChanged();
    }

    @NonNull
    @Override
    public Holder onCreateViewHolder(@NonNull ViewGroup parent, int viewType) {
        ItemDeviceBinding binding = ItemDeviceBinding.inflate(
                LayoutInflater.from(parent.getContext()), parent, false);
        return new Holder(binding);
    }

    @Override
    public void onBindViewHolder(@NonNull Holder holder, int position) {
        holder.bind(items.get(position), callbacks);
    }

    @Override
    public int getItemCount() {
        return items.size();
    }

    static final class Holder extends RecyclerView.ViewHolder {
        private final ItemDeviceBinding binding;

        Holder(ItemDeviceBinding binding) {
            super(binding.getRoot());
            this.binding = binding;
        }

        void bind(Device device, Callbacks callbacks) {
            binding.name.setText(device.name.isEmpty() ? "Unknown computer" : device.name);
            String subtitle = device.isOffline()
                    ? (device.lastAddress.isEmpty()
                        ? "Paired · not nearby"
                        : "Paired · last " + device.lastAddress)
                    : device.address + (device.known ? " · paired" : "");
            binding.subtitle.setText(subtitle);

            int dot;
            if (device.connected) {
                dot = Color.parseColor("#22C55E");
            } else if (device.known) {
                dot = Color.parseColor("#2DD4BF");
            } else {
                dot = Color.parseColor("#6B7280");
            }
            binding.dot.setBackgroundTintList(ColorStateList.valueOf(dot));

            if (device.connected) {
                binding.action.setText(R.string.connected);
                binding.action.setOnClickListener(v -> callbacks.onConnect(device));
            } else if (device.isOffline()) {
                binding.action.setText(R.string.forget);
                binding.action.setOnClickListener(v -> callbacks.onForget(device));
            } else {
                binding.action.setText(R.string.connect);
                binding.action.setOnClickListener(v -> callbacks.onConnect(device));
            }

            binding.getRoot().setOnClickListener(v -> {
                if (!device.isOffline()) {
                    callbacks.onConnect(device);
                }
            });
            binding.getRoot().setOnLongClickListener(v -> {
                if (device.known || device.connected) {
                    callbacks.onForget(device);
                    return true;
                }
                return false;
            });
        }
    }
}
