package live.tabloza.unycast.airplaytest;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.InputType;
import android.view.View;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.RadioButton;
import android.widget.RadioGroup;
import android.widget.ScrollView;
import android.widget.TextView;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/** Finds AirPlay TVs, pairs with the code on screen and loops a test clip. */
public final class MainActivity extends Activity {
    private static final int[] DELAYS = {250, 500, 1000};

    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final Handler main = new Handler(Looper.getMainLooper());
    private final StringBuilder events = new StringBuilder();
    private final long opened = SystemClock.elapsedRealtime();

    private SharedPreferences saved;
    private WifiManager.MulticastLock multicast;
    private WifiManager.WifiLock wifi;
    private File trace;
    private TextView state;
    private LinearLayout list;
    private Button search;
    private Button stop;
    private RadioGroup delays;
    private String lastState = "";
    private boolean running;
    private boolean busy;

    private interface Call { String run() throws Exception; }
    private interface Done { void accept(JSONObject answer); }

    @Override
    protected void onCreate(Bundle bundle) {
        super.onCreate(bundle);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        saved = getSharedPreferences("pairings", MODE_PRIVATE);
        WifiManager manager = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
        multicast = manager.createMulticastLock("airplaytest");
        multicast.setReferenceCounted(false);
        wifi = manager.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "airplaytest");
        wifi.setReferenceCounted(false);
        trace = new File(getFilesDir(), "trace.txt");
        buildScreen();
        note("Prova AirPlay " + version() + ", " + Build.MANUFACTURER + " " + Build.MODEL
                + ", Android " + Build.VERSION.RELEASE);
        call(() -> Native.init(trace.getPath()), answer -> search());
    }

    @Override
    protected void onDestroy() {
        main.removeCallbacksAndMessages(null);
        worker.execute(Native::stop);
        worker.shutdown();
        multicast.release();
        wifi.release();
        super.onDestroy();
    }

    private void buildScreen() {
        int gap = Math.round(16 * getResources().getDisplayMetrics().density);
        LinearLayout page = new LinearLayout(this);
        page.setOrientation(LinearLayout.VERTICAL);
        page.setPadding(gap, gap, gap, gap);

        page.addView(text("Telefono e TV sulla stessa rete Wi‑Fi. Sulla Samsung: Impostazioni, "
                + "AirPlay, «Richiedi codice» su «Solo la prima volta». Poi tocca la TV.\n\n"
                + "Sulla TV deve comparire un orologio in movimento, con un lampo bianco e un bip "
                + "insieme ogni secondo.", 15));
        state = text("", 18);
        state.setPadding(0, gap, 0, gap);
        page.addView(state);
        stop = button("Ferma la prova", view -> stopTest());
        stop.setVisibility(View.GONE);
        page.addView(stop);
        search = button("Cerca di nuovo", view -> search());
        page.addView(search);
        list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        page.addView(list);

        TextView title = text("Ritardo (aumentalo se immagini o suono saltano)", 15);
        title.setPadding(0, gap, 0, 0);
        page.addView(title);
        delays = new RadioGroup(this);
        delays.setOrientation(LinearLayout.HORIZONTAL);
        for (int delay : DELAYS) {
            RadioButton option = new RadioButton(this);
            option.setId(delay);
            option.setText(String.format(Locale.ITALY, "%d ms  ", delay));
            delays.addView(option);
        }
        delays.check(DELAYS[0]);
        page.addView(delays);

        page.addView(button("Invia il rapporto", view -> share()));
        page.addView(button("Dimentica gli abbinamenti", view -> {
            saved.edit().clear().apply();
            note("Abbinamenti cancellati");
            state.setText("Abbinamenti cancellati.");
        }));

        ScrollView scroll = new ScrollView(this);
        scroll.setFitsSystemWindows(true);
        scroll.addView(page);
        setContentView(scroll);
    }

    private TextView text(String value, int size) {
        TextView view = new TextView(this);
        view.setText(value);
        view.setTextSize(size);
        return view;
    }

    private Button button(String label, View.OnClickListener action) {
        Button view = new Button(this);
        view.setText(label);
        view.setAllCaps(false);
        view.setOnClickListener(action);
        return view;
    }

    private void search() {
        setBusy(true, "Cerco le TV…");
        list.removeAllViews();
        multicast.acquire();
        call(Native::discover, answer -> {
            multicast.release();
            if (answer.has("code")) {
                failed("Ricerca", answer);
                return;
            }
            JSONArray found = answer.optJSONArray("ok");
            int count = found == null ? 0 : found.length();
            note("Ricerca: " + count + " ricevitori AirPlay");
            setBusy(false, count == 0
                    ? "Nessuna TV AirPlay trovata. Controlla il Wi‑Fi e che AirPlay sia attivo sulla TV."
                    : "Tocca la TV da provare.");
            for (int i = 0; i < count; i++) addReceiver(found.optJSONObject(i));
        });
    }

    private void addReceiver(JSONObject receiver) {
        String kind = receiver.optString("kind");
        note("Ricevitore " + (list.getChildCount() + 1) + ": " + kind);
        String about = "mirror".equals(kind) ? "AirPlay 2, duplicazione"
                : "url".equals(kind) ? "AirPlay 1, video da indirizzo"
                : "Apple TV meno recenti con FairPlay: prova solo il video da indirizzo";
        list.addView(button(receiver.optString("name") + "\n" + about, view -> {
            if (busy || running) return;
            note("Scelto: " + kind + ", ritardo " + delays.getCheckedRadioButtonId() + " ms");
            begin(receiver, true);
        }));
    }

    private void begin(JSONObject receiver, boolean mayPair) {
        String target = receiver.optString("endpoint");
        String key = receiver.optJSONObject("endpoint").optString("id");
        boolean mirror = "mirror".equals(receiver.optString("kind"));
        int delay = delays.getCheckedRadioButtonId();
        setBusy(true, "Mi collego alla TV. Può volerci mezzo minuto…");
        call(() -> Native.start(target, saved.getString(key, ""), mirror, delay,
                asset("clip.h264"), asset("clip.aac")), answer -> {
            if ("PairingRequired".equals(answer.optString("code")) && mayPair) {
                note("La TV chiede il codice");
                pair(receiver, target, key);
            } else if (answer.has("code")) {
                failed("Avvio", answer);
            } else {
                note("Sessione avviata");
                running = true;
                lastState = "";
                wifi.acquire();
                stop.setVisibility(View.VISIBLE);
                setBusy(false, "Trasmissione avviata. Guarda la TV.");
                main.postDelayed(this::poll, 1000);
            }
        });
    }

    private void pair(JSONObject receiver, String target, String key) {
        setBusy(true, "Chiedo alla TV di mostrare il codice…");
        call(() -> Native.pairStart(target), answer -> {
            if (answer.has("code")) {
                failed("Richiesta del codice", answer);
                return;
            }
            EditText input = new EditText(this);
            input.setInputType(InputType.TYPE_CLASS_NUMBER);
            new AlertDialog.Builder(this)
                    .setTitle("Codice mostrato sulla TV")
                    .setView(input)
                    .setCancelable(false)
                    .setNegativeButton("Annulla", (dialog, which) -> {
                        note("Codice non inserito");
                        setBusy(false, "Abbinamento annullato.");
                    })
                    .setPositiveButton("Continua", (dialog, which) ->
                            finishPairing(receiver, key, input.getText().toString().trim()))
                    .show();
        });
    }

    private void finishPairing(JSONObject receiver, String key, String code) {
        setBusy(true, "Verifico il codice…");
        call(() -> Native.pairFinish(code), answer -> {
            if (answer.has("code")) {
                failed("Abbinamento", answer);
                return;
            }
            note("Abbinamento riuscito");
            saved.edit().putString(key, answer.optString("ok")).apply();
            begin(receiver, false);
        });
    }

    private void poll() {
        if (!running) return;
        call(Native::status, answer -> {
            if (!running) return;
            JSONObject now = answer.optJSONObject("ok");
            String name = now == null ? answer.optString("message") : label(now.optString("state"));
            if (!name.equals(lastState)) {
                note("Stato: " + name + (now == null ? "" : " " + now));
                lastState = name;
            }
            state.setText(name);
            main.postDelayed(this::poll, 1000);
        });
    }

    private static String label(String state) {
        switch (state) {
            case "loading": return "In attesa della TV…";
            case "playing": return "La TV riceve. Vedi l'orologio e senti il bip?";
            case "idle": return "La TV ha chiuso la trasmissione.";
            case "failed": return "Collegamento con la TV perso.";
            default: return state;
        }
    }

    private void stopTest() {
        running = false;
        stop.setVisibility(View.GONE);
        setBusy(true, "Fermo la prova…");
        call(Native::stop, answer -> {
            wifi.release();
            note("Prova fermata: " + answer);
            setBusy(false, "Prova fermata.");
            String[] questions = {"Si vedevano le immagini", "Il movimento era fluido",
                    "Si sentiva il bip", "Lampo e bip erano insieme"};
            boolean[] yes = new boolean[questions.length];
            new AlertDialog.Builder(this)
                    .setTitle("Com'è andata sulla TV?")
                    .setMultiChoiceItems(questions, yes, (dialog, which, on) -> yes[which] = on)
                    .setCancelable(false)
                    .setPositiveButton("Fatto", (dialog, which) -> {
                        for (int i = 0; i < yes.length; i++) {
                            note(questions[i] + ": " + (yes[i] ? "sì" : "no"));
                        }
                        state.setText("Grazie. Ora tocca «Invia il rapporto».");
                    })
                    .show();
        });
    }

    private void failed(String step, JSONObject answer) {
        String message = answer.optString("message");
        note(step + ": " + answer.optString("code") + ", " + message);
        setBusy(false, step + " non riuscito.\n" + message);
    }

    private void setBusy(boolean value, String message) {
        busy = value;
        search.setEnabled(!value && !running);
        state.setText(message);
    }

    private void note(String event) {
        events.append(String.format(Locale.ROOT, "%7.1f  %s%n",
                (SystemClock.elapsedRealtime() - opened) / 1000.0, event));
    }

    /** Events and the library's trace, without addresses; names and keys are never in them. */
    private void share() {
        String details;
        try {
            details = new String(Files.readAllBytes(trace.toPath()), StandardCharsets.UTF_8);
        } catch (IOException error) {
            details = "";
        }
        int limit = 60_000;
        if (details.length() > limit) {
            details = details.substring(0, limit / 2) + "\n[…]\n"
                    + details.substring(details.length() - limit / 2);
        }
        String report = (events + "\n--- UnyCast ---\n" + details)
                .replaceAll("\\b\\d{1,3}(\\.\\d{1,3}){3}\\b", "[ip]");
        Intent send = new Intent(Intent.ACTION_SEND).setType("text/plain")
                .putExtra(Intent.EXTRA_SUBJECT, "Prova AirPlay")
                .putExtra(Intent.EXTRA_TEXT, report);
        startActivity(Intent.createChooser(send, "Invia il rapporto"));
    }

    private void call(Call work, Done done) {
        worker.execute(() -> {
            JSONObject answer;
            try {
                answer = new JSONObject(work.run());
            } catch (Exception error) {
                answer = new JSONObject();
                try {
                    answer.put("code", "App").put("message", String.valueOf(error.getMessage()));
                } catch (JSONException ignored) {
                    // Constant keys and a string: cannot fail.
                }
            }
            JSONObject result = answer;
            main.post(() -> {
                if (!isDestroyed()) done.accept(result);
            });
        });
    }

    private byte[] asset(String name) throws IOException {
        try (InputStream in = getAssets().open(name)) {
            // InputStream.readAllBytes needs Android 13.
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] chunk = new byte[64 * 1024];
            for (int read; (read = in.read(chunk)) > 0; ) out.write(chunk, 0, read);
            return out.toByteArray();
        }
    }

    private String version() {
        try {
            return getPackageManager().getPackageInfo(getPackageName(), 0).versionName;
        } catch (Exception error) {
            return "?";
        }
    }
}
