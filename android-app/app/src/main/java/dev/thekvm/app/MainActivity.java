package dev.thekvm.app;

import android.content.pm.ActivityInfo;
import android.hardware.Sensor;
import android.hardware.SensorEvent;
import android.hardware.SensorEventListener;
import android.hardware.SensorManager;
import android.os.Bundle;
import android.view.View;

import androidx.annotation.NonNull;
import androidx.appcompat.app.AppCompatActivity;
import androidx.fragment.app.Fragment;

import dev.thekvm.app.databinding.ActivityMainBinding;

/**
 * Hosts the three screens behind a Material 3 bottom bar. It follows the
 * engine's phase on every transition, so finishing a connection drops the user
 * straight onto the trackpad, and disconnecting returns them to Devices — but
 * it never yanks them back while they are deliberately on another tab.
 *
 * While controlling a computer it also owns the two-position orientation
 * lock: the rotation-vector sensor (fused gyroscope, accelerometer fallback)
 * flips between portrait (0°) and landscape (90°), and the screen orientation
 * follows so the trackpad, header and type bar re-layout for the new shape.
 */
public class MainActivity extends AppCompatActivity implements NativeBridge.Listener {

    private ActivityMainBinding binding;
    private String lastPhase = null;

    private SensorManager sensorManager;
    private Sensor orientationSensor;
    private boolean sensorRegistered;
    private boolean started;
    private boolean resumed;
    private boolean controlPhase;
    private boolean orientationLocked;
    private final float[] rotationMatrix = new float[9];

    /** Last gravity-derived physical bucket: -1 unknown, 0 portrait, 1 landscape. */
    private static int sLastSensorBucket = -1;
    /** True after the rotate icon forces an orientation; cleared by the next
     *  genuine physical rotation so the sensor can take over again. */
    private static boolean sManualOverride = false;

    private final SensorEventListener orientationListener = new SensorEventListener() {
        @Override
        public void onSensorChanged(SensorEvent event) {
            int bucket = sensorBucket(event);
            if (bucket < 0) {
                return;
            }
            if (sLastSensorBucket == -1) {
                sLastSensorBucket = bucket;
                if (!sManualOverride) {
                    Native.nativeSetRotation(bucket);
                }
                return;
            }
            if (bucket == sLastSensorBucket) {
                return;
            }
            sLastSensorBucket = bucket;
            sManualOverride = false;
            Native.nativeSetRotation(bucket);
        }

        @Override
        public void onAccuracyChanged(Sensor sensor, int accuracy) {
        }
    };

    /** Manual rotate icon: switch 0° <-> 90°; sensor resumes on the next
     *  physical orientation change. */
    public static void toggleTrackpadRotation() {
        sManualOverride = true;
        Native.nativeCycleRotation();
    }

    private int sensorBucket(SensorEvent event) {
        float gx;
        float gy;
        int type = event.sensor.getType();
        if (type == Sensor.TYPE_ROTATION_VECTOR) {
            SensorManager.getRotationMatrixFromVector(rotationMatrix, event.values);
            // Third row of the rotation matrix is world-up expressed in
            // device coordinates: (0, 1, 0) portrait upright, (±1, 0, 0)
            // landscape, (0, 0, 1) flat.
            gx = rotationMatrix[6];
            gy = rotationMatrix[7];
        } else if (type == Sensor.TYPE_ACCELEROMETER) {
            float ax = event.values[0];
            float ay = event.values[1];
            float az = event.values[2];
            float norm = (float) Math.sqrt(ax * ax + ay * ay + az * az);
            if (norm < 1f) {
                return -1;
            }
            gx = ax / norm;
            gy = ay / norm;
        } else {
            return -1;
        }
        float horizontal = Math.abs(gx);
        float vertical = Math.abs(gy);
        // Flat on a table: neither axis dominates; keep the current one.
        if (horizontal < 0.25f && vertical < 0.25f) {
            return -1;
        }
        // Wide dead-band around 45° gives hysteresis so small hand tilts
        // never flap the screen between the two allowed positions.
        if (horizontal > vertical * 1.35f) {
            return 1;
        }
        if (vertical > horizontal * 1.35f) {
            return 0;
        }
        return -1;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        // Drop the starting/splash theme before any view is inflated.
        setTheme(R.style.Theme_TheKVM);
        super.onCreate(savedInstanceState);
        binding = ActivityMainBinding.inflate(getLayoutInflater());
        setContentView(binding.getRoot());

        sensorManager = (SensorManager) getSystemService(SENSOR_SERVICE);
        if (sensorManager != null) {
            orientationSensor = sensorManager.getDefaultSensor(Sensor.TYPE_ROTATION_VECTOR);
            if (orientationSensor == null) {
                orientationSensor = sensorManager.getDefaultSensor(Sensor.TYPE_ACCELEROMETER);
            }
        }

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

        AppState initial = NativeBridge.get().state();
        controlPhase = "control".equals(initial.phase);
        int wanted = controlPhase
                ? R.id.nav_trackpad
                : ("settings".equals(initial.phase) ? R.id.nav_settings : R.id.nav_devices);
        binding.bottomNav.setSelectedItemId(wanted);
        // setSelectedItemId normally runs the listener, but if the menu already
        // considers that item selected it can be skipped. Make sure the host is
        // never left empty (which would look like a stuck dark/blank screen).
        getSupportFragmentManager().executePendingTransactions();
        if (getSupportFragmentManager().findFragmentById(R.id.nav_host) == null) {
            if (wanted == R.id.nav_trackpad) {
                show(new TrackpadFragment());
            } else if (wanted == R.id.nav_settings) {
                show(new SettingsFragment());
            } else {
                show(new DevicesFragment());
            }
        }
        binding.bottomNav.setVisibility(controlPhase ? View.GONE : View.VISIBLE);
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
        started = true;
        NativeBridge.get().addListener(this);
        updateSensorRegistration();
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        updateSensorRegistration();
    }

    @Override
    protected void onPause() {
        resumed = false;
        updateSensorRegistration();
        super.onPause();
    }

    @Override
    protected void onStop() {
        NativeBridge.get().removeListener(this);
        started = false;
        updateSensorRegistration();
        super.onStop();
    }

    private void updateSensorRegistration() {
        boolean want = started && resumed && controlPhase
                && sensorManager != null && orientationSensor != null;
        if (want == sensorRegistered) {
            return;
        }
        if (want) {
            sensorRegistered = sensorManager.registerListener(
                    orientationListener, orientationSensor, SensorManager.SENSOR_DELAY_UI);
        } else {
            sensorManager.unregisterListener(orientationListener);
            sensorRegistered = false;
        }
    }

    private void applyOrientationLock(int rotation) {
        // Two positions only: 0 = portrait, 1 = landscape (90°). Sensor
        // landscape keeps the UI upright whichever way the phone is held
        // sideways while still staying strictly horizontal.
        int desired = ((rotation & 1) == 1)
                ? ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                : ActivityInfo.SCREEN_ORIENTATION_PORTRAIT;
        orientationLocked = true;
        if (getRequestedOrientation() != desired) {
            setRequestedOrientation(desired);
        }
    }

    private void releaseOrientationLock() {
        if (!orientationLocked) {
            return;
        }
        orientationLocked = false;
        if (getRequestedOrientation() != ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED) {
            setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED);
        }
    }

    @Override
    public void onState(AppState state) {
        if (binding == null) {
            return;
        }
        controlPhase = "control".equals(state.phase);
        if (!state.phase.equals(lastPhase)) {
            lastPhase = state.phase;
            int wanted;
            if (controlPhase) {
                wanted = R.id.nav_trackpad;
            } else if ("settings".equals(state.phase)) {
                wanted = R.id.nav_settings;
            } else {
                wanted = R.id.nav_devices;
            }
            if (binding.bottomNav.getSelectedItemId() != wanted) {
                binding.bottomNav.setSelectedItemId(wanted);
            }
            // While driving, the labeled bottom bar is pure height theft.
            binding.bottomNav.setVisibility(controlPhase ? View.GONE : View.VISIBLE);
        }
        if (controlPhase) {
            applyOrientationLock(state.rotation);
        } else {
            releaseOrientationLock();
        }
        updateSensorRegistration();
    }
}
