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

/** Observe already available internet networks without changing the process default or bringing up a radio. */
final class BypassNetworks extends ConnectivityManager.NetworkCallback {
    private static BypassNetworks active;
    private static native void systemRouteChanged();
    private final ConnectivityManager.NetworkCallback system = new ConnectivityManager.NetworkCallback() {
        private Network current;
        private LinkProperties properties;

        @Override public void onLinkPropertiesChanged(Network network, LinkProperties next) {
            synchronized (BypassNetworks.class) {
                if (active != BypassNetworks.this || (network.equals(current) && next.equals(properties))) return;
                current = network;
                properties = next;
                systemRouteChanged();
            }
        }

        @Override public void onLost(Network network) {
            synchronized (BypassNetworks.class) {
                if (active != BypassNetworks.this || !network.equals(current)) return;
                current = null;
                properties = null;
                systemRouteChanged();
            }
        }
    };
    private final Map<Network, LinkProperties> links = new HashMap<>();
    private static native void networksChanged(String networks);

    static synchronized void monitor(ConnectivityManager cm, boolean enabled) {
        if ((active != null) == enabled || cm == null) return;
        try {
            if (enabled) {
                active = new BypassNetworks();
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
                BypassNetworks previous = active;
                active = null;
                networksChanged("[]");
                try { cm.unregisterNetworkCallback(previous); }
                finally { cm.unregisterNetworkCallback(previous.system); }
            }
        } catch (RuntimeException e) {
            active = null;
            networksChanged("[]");
            Log.w("paxri", "Observing available networks", e);
        }
    }

    @Override public void onLinkPropertiesChanged(Network network, LinkProperties properties) {
        synchronized (BypassNetworks.class) {
            if (this != active) return;
            links.put(network, properties);
            publish();
        }
    }

    @Override public void onLost(Network network) {
        synchronized (BypassNetworks.class) {
            if (this == active && links.remove(network) != null) publish();
        }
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
                if (addresses.length() > 0) networks.put(new JSONObject()
                    .put("id", entry.getKey().getNetworkHandle()).put("addresses", addresses).put("dns", dns));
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
