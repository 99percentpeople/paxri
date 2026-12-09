package org.paxri.android;

import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.util.Log;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.ProxySelector;
import java.net.URI;
import java.util.HashMap;
import java.util.Map;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Observe available non-VPN internet networks without changing the process default.
 * Optionally requests cellular on demand while an auxiliary multi-interface link is active.
 */
final class BypassNetworks extends ConnectivityManager.NetworkCallback {
    private static final int CELLULAR_DEMAND_TIMEOUT_MS = 4500;
    private static BypassNetworks active;
    private static ConnectivityManager.NetworkCallback cellularDemand;
    private static native void systemRouteChanged();
    private static native void secondaryNetworkUnavailable();
    private final ConnectivityManager cm;
    private Network defaultNetwork;
    private final ConnectivityManager.NetworkCallback system = new ConnectivityManager.NetworkCallback() {
        private Network current;
        private LinkProperties properties;

        @Override public void onAvailable(Network network) {
            synchronized (BypassNetworks.class) {
                if (active != BypassNetworks.this || network.equals(defaultNetwork)) return;
                defaultNetwork = network;
                publish();
            }
        }

        @Override public void onLinkPropertiesChanged(Network network, LinkProperties next) {
            synchronized (BypassNetworks.class) {
                if (active != BypassNetworks.this) return;
                boolean defaultChanged = !network.equals(defaultNetwork);
                defaultNetwork = network;
                if (defaultChanged) publish();
                if (network.equals(current) && next.equals(properties)) return;
                current = network;
                properties = next;
                systemRouteChanged();
            }
        }

        @Override public void onLost(Network network) {
            synchronized (BypassNetworks.class) {
                if (active != BypassNetworks.this) return;
                if (network.equals(defaultNetwork)) {
                    defaultNetwork = null;
                    publish();
                }
                if (!network.equals(current)) return;
                current = null;
                properties = null;
                systemRouteChanged();
            }
        }
    };
    private final Map<Network, LinkProperties> links = new HashMap<>();
    private final Map<Network, String> transports = new HashMap<>();
    private static native void networksChanged(String networks);

    private BypassNetworks(ConnectivityManager cm) {
        this.cm = cm;
    }

    static synchronized void monitor(ConnectivityManager cm, boolean enabled) {
        if ((active != null) == enabled || cm == null) return;
        try {
            if (enabled) {
                active = new BypassNetworks(cm);
                active.defaultNetwork = cm.getActiveNetwork();
                cm.registerNetworkCallback(new NetworkRequest.Builder()
                    .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                    .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build(), active);
                try {
                    cm.registerDefaultNetworkCallback(active.system);
                } catch (RuntimeException e) {
                    cm.unregisterNetworkCallback(active);
                    throw e;
                }
            } else {
                releaseCellularLocked(cm);
                BypassNetworks previous = active;
                active = null;
                networksChanged("[]");
                try { cm.unregisterNetworkCallback(previous); }
                finally { cm.unregisterNetworkCallback(previous.system); }
            }
        } catch (RuntimeException e) {
            releaseCellularLocked(cm);
            active = null;
            networksChanged("[]");
            Log.w("paxri", "Observing available networks", e);
        }
    }

    static synchronized void setCellularDemand(ConnectivityManager cm, boolean needed) {
        if (cm == null) return;
        if (!needed || active == null) {
            releaseCellularLocked(cm);
            return;
        }
        if (cellularDemand != null) return;
        final BypassNetworks owner = active;
        ConnectivityManager.NetworkCallback callback = new ConnectivityManager.NetworkCallback() {
            @Override public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) {
                synchronized (BypassNetworks.class) {
                    if (active != owner || cellularDemand != this) return;
                    owner.transports.put(network, transportLabel(caps));
                    if (owner.links.containsKey(network)) owner.publish();
                }
            }

            @Override public void onLinkPropertiesChanged(Network network, LinkProperties properties) {
                synchronized (BypassNetworks.class) {
                    if (active != owner || cellularDemand != this) return;
                    owner.recordTransportLocked(network);
                    owner.links.put(network, properties);
                    owner.publish();
                }
            }

            @Override public void onLost(Network network) {
                synchronized (BypassNetworks.class) {
                    if (active == owner && cellularDemand == this) {
                        owner.transports.remove(network);
                        if (owner.links.remove(network) != null) owner.publish();
                    }
                }
            }

            @Override public void onUnavailable() {
                synchronized (BypassNetworks.class) {
                    if (active != owner || cellularDemand != this) return;
                    cellularDemand = null;
                    secondaryNetworkUnavailable();
                }
            }
        };
        try {
            cellularDemand = callback;
            cm.requestNetwork(new NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                .build(), callback, CELLULAR_DEMAND_TIMEOUT_MS);
        } catch (RuntimeException e) {
            cellularDemand = null;
            Log.w("paxri", "Requesting cellular network for auxiliary path", e);
            secondaryNetworkUnavailable();
        }
    }

    private static void releaseCellularLocked(ConnectivityManager cm) {
        ConnectivityManager.NetworkCallback previous = cellularDemand;
        cellularDemand = null;
        if (previous != null && cm != null) {
            try { cm.unregisterNetworkCallback(previous); }
            catch (RuntimeException ignored) {}
        }
    }

    @Override public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) {
        synchronized (BypassNetworks.class) {
            if (this != active) return;
            String label = transportLabel(caps);
            if (!label.equals(transports.put(network, label)) && links.containsKey(network)) {
                publish();
            }
        }
    }

    @Override public void onLinkPropertiesChanged(Network network, LinkProperties properties) {
        synchronized (BypassNetworks.class) {
            if (this != active) return;
            recordTransportLocked(network);
            links.put(network, properties);
            publish();
        }
    }

    @Override public void onLost(Network network) {
        synchronized (BypassNetworks.class) {
            if (this == active) {
                transports.remove(network);
                if (links.remove(network) != null) publish();
            }
        }
    }

    private void recordTransportLocked(Network network) {
        if (transports.containsKey(network) || cm == null) return;
        try {
            transports.put(network, transportLabel(cm.getNetworkCapabilities(network)));
        } catch (RuntimeException ignored) {}
    }

    private static String transportLabel(NetworkCapabilities caps) {
        if (caps == null) return "other";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) return "cellular";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) return "wifi";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) return "ethernet";
        return "other";
    }

    private static String ip(InetAddress address) {
        // Network handles carry the scope. Rust IpAddr accepts an unscoped literal.
        return address.getHostAddress().split("%", 2)[0];
    }

    private void publish() {
        JSONArray networks = new JSONArray();
        try {
            for (Map.Entry<Network, LinkProperties> entry : links.entrySet()) {
                JSONArray addresses = new JSONArray();
                for (LinkAddress address : entry.getValue().getLinkAddresses()) {
                    InetAddress a = address.getAddress();
                    if (!a.isLoopbackAddress() && !a.isLinkLocalAddress() && !a.isAnyLocalAddress())
                        addresses.put(ip(a));
                }
                JSONArray dns = new JSONArray();
                for (InetAddress a : entry.getValue().getDnsServers()) dns.put(ip(a));
                String transport = transports.get(entry.getKey());
                if (transport == null) transport = "other";
                boolean isDefault = entry.getKey().equals(defaultNetwork);
                if (addresses.length() > 0) networks.put(new JSONObject()
                    .put("id", entry.getKey().getNetworkHandle())
                    .put("addresses", addresses)
                    .put("dns", dns)
                    .put("transport", transport)
                    .put("default", isDefault));
            }
            networksChanged(networks.toString());
        } catch (org.json.JSONException e) { Log.w("paxri", "Reading network properties", e); }
    }

    static String resolve(long handle, String host) {
        try {
            StringBuilder result = new StringBuilder();
            for (InetAddress address : Network.fromNetworkHandle(handle).getAllByName(host))
                result.append(ip(address)).append('\n');
            return result.toString();
        } catch (java.io.IOException | RuntimeException e) { return ""; }
    }

    static String proxy(String url) {
        try {
            for (Proxy proxy : ProxySelector.getDefault().select(URI.create(url))) {
                if (proxy.type() == Proxy.Type.DIRECT) return "";
                if (proxy.type() == Proxy.Type.HTTP && proxy.address() instanceof InetSocketAddress) {
                    InetSocketAddress address = (InetSocketAddress) proxy.address();
                    return new URI("http", null, address.getHostString(), address.getPort(), null, null, null).toString();
                }
            }
        } catch (RuntimeException | java.net.URISyntaxException e) { Log.w("paxri", "Reading system proxy", e); }
        return "";
    }
}
