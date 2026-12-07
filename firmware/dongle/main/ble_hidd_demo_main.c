/*
 * SPDX-FileCopyrightText: 2021-2025 Espressif Systems (Shanghai) CO LTD
 *
 * SPDX-License-Identifier: Unlicense OR CC0-1.0
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "freertos/event_groups.h"
#include "freertos/ringbuf.h"
#include "esp_system.h"
#include "esp_event.h"
#include "esp_log.h"
#include "nvs_flash.h"
#include "esp_bt.h"

#include "esp_hidd_prf_api.h"
#include "esp_bt_defs.h"
#include "esp_gap_ble_api.h"
#include "esp_gatts_api.h"
#include "esp_gatt_defs.h"
#include "esp_bt_main.h"
#include "esp_bt_device.h"
#include "driver/gpio.h"
#include "hid_dev.h"
#include "driver/usb_serial_jtag.h"
#include "esp_mac.h"
#include "esp_timer.h"
#include "nvs.h"
#include "scurry_ffi.h"
#include "esp_gatt_common_api.h"
#include "scurry_ctl_svc.h"
#include "scurry_button.h"
#include "scurry_display.h"
#include "scurry_led.h"
#include "scurry_ota.h"

/**
 * Brief:
 * This example Implemented BLE HID device profile related functions, in which the HID device
 * has 4 Reports (1 is mouse, 2 is keyboard and LED, 3 is Consumer Devices, 4 is Vendor devices).
 * Users can choose different reports according to their own application scenarios.
 * BLE HID profile inheritance and USB HID class.
 */

/**
 * Note:
 * 1. Win10 does not support vendor report , So SUPPORT_REPORT_VENDOR is always set to FALSE, it defines in hidd_le_prf_int.h
 * 2. Update connection parameters are not allowed during iPhone HID encryption, slave turns
 * off the ability to automatically update connection parameters during encryption.
 * 3. After our HID device is connected, the iPhones write 1 to the Report Characteristic Configuration Descriptor,
 * even if the HID encryption is not completed. This should actually be written 1 after the HID encryption is completed.
 * we modify the permissions of the Report Characteristic Configuration Descriptor to `ESP_GATT_PERM_READ | ESP_GATT_PERM_WRITE_ENCRYPTED`.
 * if you got `GATT_INSUF_ENCRYPTION` error, please ignore.
 */

#define HID_DEMO_TAG "HID_DEMO"

/* Subsystem readiness flags checked by the OTA probation self-check before
   confirming a newly flashed image. */
static volatile bool scurry_ble_init_ok = false;
static volatile bool scurry_hid_ready = false;
static volatile bool scurry_usb_ready = false;

static bool scurry_subsystems_healthy(void)
{
    return scurry_ble_init_ok && scurry_hid_ready && scurry_usb_ready;
}

/* scurry spike: the demo kept exactly one conn_id and overwrote it on every
   connect, so a second host silently displaced the first. Track them all --
   the point of this spike is to see how many survive at once. */
#define SCURRY_MAX_HOSTS 4

/* Total live connections, targets and controller together. The connection table
   counts only targets, so it cannot answer "is there room for another link" --
   and with the controller occupying one of the four the radio allows, the
   wireless answer is three targets rather than four. */
static int scurry_total_conns = 0;
#define SCURRY_ACL_LIMIT 4

static uint16_t      scurry_conns[SCURRY_MAX_HOSTS];
static bool          scurry_conn_used[SCURRY_MAX_HOSTS];
/* The disconnect event reports only remote_bda, never conn_id (connect gives
   both). So the peer address is the only key that works across both events,
   and it has to be stored on connect to be usable on disconnect. */
static esp_bd_addr_t scurry_conn_bda[SCURRY_MAX_HOSTS];

/* Defined with the source model further down; called from the connection
   callbacks and SET_WIRELESS handler, which appear well before it. */
static void scurry_controller_gone(const esp_bd_addr_t bda);
static void scurry_controllers_reset(void);

static int scurry_conn_count(void)
{
    int n = 0;
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (scurry_conn_used[i]) n++;
    }
    return n;
}

/* Recompute which nodes the layout may route to. Node ids are slot + 1. */
static void scurry_publish_available(void)
{
    uint32_t mask = 1; /* node 0, the controller's own screen, always */
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (scurry_conn_used[i]) {
            mask |= 1u << (i + 1);
        }
    }
    scurry_layout_set_available(mask);
}

static void scurry_conn_add(uint16_t conn_id, esp_bd_addr_t bda)
{
    /* The wireless controller connects as an ordinary central, so it arrives
       here looking exactly like a target. Seating it would cost a screen slot
       and, worse, route the pointer to the very machine the pointer came from.
       Observed: a Mac bonding for the control link took node 1 and displaced
       the phone that was pinned to it. */
    if (scurry_ctl_svc_is_pinned(bda)) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: %02x:%02x:%02x:%02x:%02x:%02x is the controller, not a target",
                 bda[0], bda[1], bda[2], bda[3], bda[4], bda[5]);
        return;
    }

    /* Prefer the node the layout pinned to this address. Slots used to be
       handed out in connection order, so after a reboot whichever machine won
       the race took node 1 -- silently swapping two screens, with the pointer
       going left to the machine that should have been on the right, and no
       error anywhere to explain it. */
    int32_t pinned = scurry_layout_node_for_address((const uint8_t *)bda);
    if (pinned > 0 && pinned <= SCURRY_MAX_HOSTS) {
        int idx = (int)pinned - 1;
        if (!scurry_conn_used[idx]) {
            scurry_conn_used[idx] = true;
            scurry_conns[idx] = conn_id;
            memcpy(scurry_conn_bda[idx], bda, sizeof(esp_bd_addr_t));
            ESP_LOGI(HID_DEMO_TAG, "scurry: %02x:%02x:%02x:%02x:%02x:%02x is node %d (pinned)",
                     bda[0], bda[1], bda[2], bda[3], bda[4], bda[5], (int)pinned);
            scurry_publish_available();
            return;
        }
        ESP_LOGW(HID_DEMO_TAG, "scurry: node %d is pinned but already in use", (int)pinned);
    }

    /* Unpinned, or its node is taken: fall back to the first free slot so an
       unrecognised machine still works and can be pinned afterwards. */
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (!scurry_conn_used[i]) {
            scurry_conn_used[i] = true;
            scurry_conns[i] = conn_id;
            memcpy(scurry_conn_bda[i], bda, sizeof(esp_bd_addr_t));
            ESP_LOGI(HID_DEMO_TAG, "scurry: %02x:%02x:%02x:%02x:%02x:%02x is node %d (unpinned)",
                     bda[0], bda[1], bda[2], bda[3], bda[4], bda[5], i + 1);
            scurry_publish_available();
            return;
        }
    }
    ESP_LOGW(HID_DEMO_TAG, "scurry: connection table full, dropping conn_id %d", conn_id);
}

static void scurry_conn_remove(esp_bd_addr_t bda)
{
    /* Belt and braces against the fault this function actually took: the HID
       profile once announced a disconnect with a null param, and the address
       derived from it reached memcmp here. Cheap, and a lost table entry is a
       far better outcome than a reboot. */
    if (bda == NULL) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: disconnect with no peer address; table left alone");
        return;
    }
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (scurry_conn_used[i] &&
            memcmp(scurry_conn_bda[i], bda, sizeof(esp_bd_addr_t)) == 0) {
            scurry_conn_used[i] = false;
            scurry_publish_available();
            return;
        }
    }
}

/* The six digits the stack generated for a bonding peer to confirm. Only ever
   set while the pairing window has the IO capability raised -- the rest of the
   time this device advertises no display and bonds Just Works, which is all a
   mouse needs and all a target should be asked for. */
static uint32_t scurry_passkey;
static bool     scurry_passkey_valid;
#define CHAR_DECLARATION_SIZE   (sizeof(uint8_t))

static void hidd_event_callback(esp_hidd_cb_event_t event, esp_hidd_cb_param_t *param);

/* Advertised as "Scurry XXXX", where XXXX is derived from this board's BT MAC.
   Stable across reboots and reflashes, distinct per board, so several dongles
   are tellable apart in a Bluetooth picker. Filled in by
   scurry_make_device_name() before the name is ever set. */
static char HIDD_DEVICE_NAME[16] = "Scurry";

/* The same address, kept rather than discarded: the display shows it, and it
   is what somebody reads off the glass to put in scurry.toml. */
static uint8_t scurry_mac[6];

static void scurry_make_device_name(void)
{
    uint8_t mac[6] = {0};
    if (esp_read_mac(mac, ESP_MAC_BT) != ESP_OK) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: no BT MAC, name stays %s", HIDD_DEVICE_NAME);
        return;
    }

    /* FNV-1a over all six bytes rather than just printing the tail. Espressif's
       OUI occupies the first three, so slicing the MAC directly would leave
       boards differing only in the last character or two. Hashing spreads the
       difference across every position. */
    uint32_t h = 2166136261u;
    for (int i = 0; i < 6; i++) {
        h ^= mac[i];
        h *= 16777619u;
    }

    /* Crockford base32: no I, L, O or U, so the id cannot be misread or
       mistyped when someone reads it off a screen. 4 chars = 20 bits. */
    static const char alpha[] = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    char id[5];
    for (int i = 0; i < 4; i++) {
        id[i] = alpha[(h >> (i * 5)) & 0x1F];
    }
    id[4] = '\0';

    memcpy(scurry_mac, mac, sizeof(scurry_mac));
    snprintf(HIDD_DEVICE_NAME, sizeof(HIDD_DEVICE_NAME), "Scurry %s", id);
    ESP_LOGI(HID_DEMO_TAG, "scurry: advertising as \"%s\" (mac %02x:%02x:%02x:%02x:%02x:%02x)",
             HIDD_DEVICE_NAME, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
}
static uint8_t hidd_service_uuid128[] = {
    /* LSB <--------------------------------------------------------------------------------> MSB */
    //first uuid, 16bit, [12],[13] is the value
    0xfb, 0x34, 0x9b, 0x5f, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x12, 0x18, 0x00, 0x00,
};

static esp_ble_adv_data_t hidd_adv_data = {
    .set_scan_rsp = false,
    .include_name = true,
    .include_txpower = true,
    .min_interval = 0x0006, //slave connection min interval, Time = min_interval * 1.25 msec
    .max_interval = 0x0010, //slave connection max interval, Time = max_interval * 1.25 msec
    /* 0x03C2 = HID Mouse. Was 0x03C0 (Generic HID), which leaves the host to
       pick an icon for an unknown HID device -- ChromeOS renders that as a game
       controller. Must match the GAP local icon set in hid_device_le_prf.c:
       hosts differ over whether they trust the advertisement or the connected
       device's GAP service, and a mismatch shows one icon while scanning and
       another once paired. */
    .appearance = ESP_BLE_APPEARANCE_HID_MOUSE,
    .manufacturer_len = 0,
    .p_manufacturer_data =  NULL,
    .service_data_len = 0,
    .p_service_data = NULL,
    .service_uuid_len = sizeof(hidd_service_uuid128),
    .p_service_uuid = hidd_service_uuid128,
    .flag = 0x6,
};

static esp_ble_adv_params_t hidd_adv_params = {
    .adv_int_min        = 0x20,
    .adv_int_max        = 0x30,
    .adv_type           = ADV_TYPE_IND,
    .own_addr_type      = BLE_ADDR_TYPE_PUBLIC,
    //.peer_addr            =
    //.peer_addr_type       =
    .channel_map        = ADV_CHNL_ALL,
    .adv_filter_policy = ADV_FILTER_ALLOW_SCAN_ANY_CON_ANY,
};


static void hidd_event_callback(esp_hidd_cb_event_t event, esp_hidd_cb_param_t *param)
{
    switch(event) {
        case ESP_HIDD_EVENT_REG_FINISH: {
            if (param->init_finish.state == ESP_HIDD_INIT_OK) {
                scurry_hid_ready = true;
                //esp_bd_addr_t rand_addr = {0x04,0x11,0x11,0x11,0x11,0x05};
                esp_ble_gap_set_device_name(HIDD_DEVICE_NAME);
                esp_ble_gap_config_adv_data(&hidd_adv_data);

            }
            break;
        }
        case ESP_BAT_EVENT_REG: {
            break;
        }
        case ESP_HIDD_EVENT_DEINIT_FINISH:
	     break;
		case ESP_HIDD_EVENT_BLE_CONNECT: {
            ESP_LOGI(HID_DEMO_TAG, "ESP_HIDD_EVENT_BLE_CONNECT");
            scurry_total_conns++;
            scurry_conn_add(param->connect.conn_id, param->connect.remote_bda);
            ESP_LOGW(HID_DEMO_TAG, "scurry: conn_id=%d, %d host(s), %d link(s) total",
                     param->connect.conn_id, scurry_conn_count(), scurry_total_conns);
            /* Keep advertising so a second target can find and bond with us.
               Without this the dongle stops being discoverable at one host and
               could never reach a second -- which would fail the spike for a
               reason that has nothing to do with whether BLE supports it.

               Bounded by the radio's link limit rather than the screen count:
               a wireless controller holds one of those links, which is what
               makes wireless mode three targets instead of four. */
            if (scurry_total_conns < SCURRY_ACL_LIMIT) {
                esp_ble_gap_start_advertising(&hidd_adv_params);
            }
            break;
        }
        case ESP_HIDD_EVENT_BLE_DISCONNECT: {
            ESP_LOGI(HID_DEMO_TAG, "ESP_HIDD_EVENT_BLE_DISCONNECT");
            /* The profile supplies the peer now. Guarded anyway, because the
               version that did not took the dongle down rather than lose one
               entry, and this callback is reached from a stack we do not own. */
            if (param != NULL) {
                scurry_conn_remove(param->disconnect.remote_bda);
                scurry_controller_gone(param->disconnect.remote_bda);
                scurry_ctl_svc_on_disconnect(param->disconnect.remote_bda);
            } else {
                ESP_LOGW(HID_DEMO_TAG, "scurry: disconnect event carried no peer");
            }
            if (scurry_total_conns > 0) {
                scurry_total_conns--;
            }
            ESP_LOGW(HID_DEMO_TAG, "scurry: disconnect, %d host(s) remain",
                     scurry_conn_count());
            esp_ble_gap_start_advertising(&hidd_adv_params);
            break;
        }
        case ESP_HIDD_EVENT_BLE_VENDOR_REPORT_WRITE_EVT: {
            ESP_LOGI(HID_DEMO_TAG, "%s, ESP_HIDD_EVENT_BLE_VENDOR_REPORT_WRITE_EVT", __func__);
            ESP_LOG_BUFFER_HEX(HID_DEMO_TAG, param->vendor_write.data, param->vendor_write.length);
            break;
        }
        case ESP_HIDD_EVENT_BLE_LED_REPORT_WRITE_EVT: {
            ESP_LOGI(HID_DEMO_TAG, "ESP_HIDD_EVENT_BLE_LED_REPORT_WRITE_EVT");
            ESP_LOG_BUFFER_HEX(HID_DEMO_TAG, param->led_write.data, param->led_write.length);
            break;
        }
        default:
            break;
    }
    return;
}

static void gap_event_handler(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t *param)
{
    switch (event) {
    case ESP_GAP_BLE_ADV_DATA_SET_COMPLETE_EVT:
        esp_ble_gap_start_advertising(&hidd_adv_params);
        break;
     case ESP_GAP_BLE_SEC_REQ_EVT:
        for(int i = 0; i < ESP_BD_ADDR_LEN; i++) {
             ESP_LOGD(HID_DEMO_TAG, "%x:",param->ble_security.ble_req.bd_addr[i]);
        }
        esp_ble_gap_security_rsp(param->ble_security.ble_req.bd_addr, true);
	 break;
     case ESP_GAP_BLE_AUTH_CMPL_EVT:
        esp_bd_addr_t bd_addr;
        memcpy(bd_addr, param->ble_security.auth_cmpl.bd_addr, sizeof(esp_bd_addr_t));
        ESP_LOGI(HID_DEMO_TAG, "remote BD_ADDR: %08x%04x",\
                (bd_addr[0] << 24) + (bd_addr[1] << 16) + (bd_addr[2] << 8) + bd_addr[3],
                (bd_addr[4] << 8) + bd_addr[5]);
        ESP_LOGI(HID_DEMO_TAG, "address type = %d", param->ble_security.auth_cmpl.addr_type);
        ESP_LOGI(HID_DEMO_TAG, "pair status = %s",param->ble_security.auth_cmpl.success ? "success" : "fail");
        /* Whatever the outcome, the digits are spent: shown for a bond that
           has now either happened or failed. Leaving them up would put a dead
           passkey on the screen for the rest of the window. */
        scurry_passkey_valid = false;
        if (param->ble_security.auth_cmpl.success) {
            ESP_LOGI(HID_DEMO_TAG, "secure connection established.");
        } else {
            ESP_LOGE(HID_DEMO_TAG, "pairing failed, reason = 0x%x",
                     param->ble_security.auth_cmpl.fail_reason);
        }
        break;
    /* The peer has been given six digits to confirm. Unreachable unless the
       pairing window raised the IO capability, so its mere arrival means
       somebody is standing at the dongle looking at the screen. */
    case ESP_GAP_BLE_PASSKEY_NOTIF_EVT:
        scurry_passkey = param->ble_security.key_notif.passkey;
        scurry_passkey_valid = true;
        ESP_LOGI(HID_DEMO_TAG, "scurry: passkey %06lu -- shown on the dongle",
                 (unsigned long)scurry_passkey);
        break;
    default:
        break;
    }
}

/* ---------------------------------------------------------------------------
 * scurry protocol v3
 *
 * 8-byte header then a length-prefixed payload. The controller sends *raw*
 * pointer motion and has no opinion about which machine it lands on -- routing
 * happens here, through the Rust layout engine in scurry-ffi, so the same
 * tested code runs whether or not a controller exists at all.
 *
 * The wire format is defined in crates/scurry-proto and described in
 * doc/protocol.md. This file must not drift from it.
 *
 * Logs share the pipe in the other direction. That is fine -- it is full duplex,
 * and the host resynchronises on the magic byte.
 * ------------------------------------------------------------------------- */


#define SCURRY_MAGIC        0x53
#define SCURRY_VERSION      3
#define SCURRY_HEADER_LEN   8
/* The protocol's cap, and it must be the protocol's cap. This read 256 while
   doc/protocol.md and scurry-proto both said 512; no config payload is large
   enough to have exposed the difference, so it sat there being wrong for free.
   An OTA chunk is not that forgiving. Five framers at 520 bytes is 2.6KB of
   the ~400KB on this part. */
#define SCURRY_MAX_PAYLOAD  512

#define SCURRY_KIND_MOUSE       0x01
#define SCURRY_KIND_KEY         0x02
#define SCURRY_KIND_PING        0x04
#define SCURRY_KIND_PONG        0x05
#define SCURRY_KIND_FOCUS       0x06
#define SCURRY_KIND_GET_CONFIG  0x10
#define SCURRY_KIND_CONFIG      0x11
#define SCURRY_KIND_SET_CONFIG  0x12
#define SCURRY_KIND_GET_STATUS  0x13
#define SCURRY_KIND_STATUS      0x14
#define SCURRY_KIND_ACK         0x15
#define SCURRY_KIND_GET_WIRELESS 0x16
#define SCURRY_KIND_WIRELESS     0x17
#define SCURRY_KIND_SET_WIRELESS 0x18
#define SCURRY_KIND_GET_FIRMWARE 0x19
#define SCURRY_KIND_FIRMWARE     0x1a
#define SCURRY_KIND_GET_IDENTITY 0x1b
#define SCURRY_KIND_IDENTITY    0x1c
#define SCURRY_KIND_OTA_BEGIN    0x20
#define SCURRY_KIND_OTA_DATA     0x21
#define SCURRY_KIND_OTA_END      0x22
#define SCURRY_KIND_OTA_ABORT    0x23
#define SCURRY_KIND_OTA_STATUS   0x24

/* SET_WIRELESS operations. */
#define SCURRY_WIRELESS_FORGET 0
#define SCURRY_WIRELESS_PAIR   1

#define SCURRY_ACK_OK              0
#define SCURRY_ACK_BAD_REQUEST     1
#define SCURRY_ACK_INVALID_LAYOUT  2
#define SCURRY_ACK_STORAGE_FAILED  3
#define SCURRY_ACK_NOT_PERMITTED   4
#define SCURRY_ACK_OTA_FAILED      5

#define SCURRY_NVS_NAMESPACE  "scurry"
#define SCURRY_NVS_KEY_LAYOUT "layout"

/* The source whose request is being answered, so a query over the cable is not
   answered into the air, and a query from one controller is not answered to
   another. */
static int scurry_reply_src = 0;

static uint16_t scurry_tx_seq = 0;
static uint8_t  scurry_focus_node = 0;
static int64_t  scurry_focus_sent_us = 0;

/* How long the current focus may go unrepeated while the pointer is moving.
   A FOCUS frame is 9 bytes against a ~125Hz 16-byte pointer stream, so at 2Hz
   the repeat costs well under a thousandth of the link. */
#define SCURRY_FOCUS_REPEAT_US 500000

/* Where a frame came from.
 *
 * The cable is one source and each connected controller is another. They are
 * genuinely independent streams: separate sequence numbering, separate
 * reassembly. Sharing either was a bug -- one sequence gate across two
 * controllers means each one's frames look like ancient stragglers to the
 * other, and the resync logic thrashes instead of either working. */
#define SCURRY_SRC_USB 0
#define SCURRY_SRC_BLE(slot) (1 + (slot))
#define SCURRY_SRC_COUNT (1 + SCURRY_MAX_CONTROLLERS)

typedef struct {
    bool seen;
    uint16_t last;
    uint8_t rejected;
} scurry_seq_t;
static scurry_seq_t scurry_seq[SCURRY_SRC_COUNT];

/* Which source may move the pointer, or -1 when nobody has yet.
 *
 * Authorisation says who *may* drive; this says who *is*. Without it every
 * authorised controller drives at once -- a laptop on the cable and a phone on
 * the radio would both feed the same layout and fight over the pointer. */
static int scurry_driver = -1;
static int64_t scurry_driver_last_us;

/* How long the driver must be quiet before another source may take over.
 *
 * Zero would flap: two sources sending at once would swap the wheel on every
 * frame. Long enough to require a deliberate pause, short enough that picking
 * up the other device feels immediate -- and it only applies when two sources
 * are genuinely active at the same time, which is the case worth being
 * conservative about. */
#define SCURRY_HANDOVER_QUIET_US 250000

/* Whether this source may move the pointer, and record that it just did. */
static bool scurry_claim(int src)
{
    int64_t now = esp_timer_get_time();
    if (scurry_driver == src) {
        scurry_driver_last_us = now;
        return true;
    }
    if (scurry_driver >= 0 && (now - scurry_driver_last_us) < SCURRY_HANDOVER_QUIET_US) {
        return false; /* somebody else is actively driving */
    }
    ESP_LOGI(HID_DEMO_TAG, "scurry: input now from source %d", src);
    scurry_driver = src;
    scurry_driver_last_us = now;
    return true;
}

/* Consecutive rejections after which the gate re-anchors. A restarted
   controller counts from zero again while we still remember a high sequence
   from the previous session, so every message looks like an ancient straggler
   and input dies silently until the counter climbs past the old value --
   thousands of messages later. Real reordering is a handful at most, so a
   sustained run of rejects means the peer restarted. */
#define SCURRY_SEQ_RESYNC_AFTER 8

/* Sequence numbers wrap at u16, so "newer" is signed distance on the wrapped
   circle, not `>`. A naive comparison would stall the stream for 32k messages
   every time the counter wrapped. Mirrors SeqGate in scurry-proto. */
static bool scurry_seq_accept(int src, uint16_t seq)
{
    scurry_seq_t *g = &scurry_seq[src];
    if (!g->seen) {
        g->seen = true;
        g->last = seq;
        g->rejected = 0;
        return true;
    }
    if ((int16_t)(seq - g->last) > 0) {
        g->last = seq;
        g->rejected = 0;
        return true;
    }
    if (g->rejected >= SCURRY_SEQ_RESYNC_AFTER) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: source %d restarted, re-anchoring at seq %u", src, seq);
        g->last = seq;
        g->rejected = 0;
        return true;
    }
    g->rejected++;
    return false;
}

/* Only the reader task emits, so one shared buffer is enough and a 520-byte
   frame does not have to live on its stack. */
static uint8_t scurry_tx_buf[SCURRY_HEADER_LEN + SCURRY_MAX_PAYLOAD];

static void scurry_frame(uint8_t kind, const uint8_t *payload, uint16_t len, uint16_t *out_total)
{
    uint8_t *h = scurry_tx_buf;
    memset(h, 0, SCURRY_HEADER_LEN);
    h[0] = SCURRY_MAGIC;
    h[1] = SCURRY_VERSION;
    h[2] = kind;
    h[4] = (uint8_t)(scurry_tx_seq & 0xFF);
    h[5] = (uint8_t)(scurry_tx_seq >> 8);
    h[6] = (uint8_t)(len & 0xFF);
    h[7] = (uint8_t)(len >> 8);
    scurry_tx_seq++;
    if (len > 0 && payload != NULL) {
        memcpy(h + SCURRY_HEADER_LEN, payload, len);
    }
    *out_total = SCURRY_HEADER_LEN + len;
}

static void scurry_write_usb(const uint8_t *buf, uint16_t total)
{
    /* 20ms, not 100: with the dongle on a wall wart and no host draining the
       port, every write would otherwise stall the reader task for a tenth of a
       second. Dropping the frame is safe now that focus is re-announced rather
       than sent once. */
    usb_serial_jtag_write_bytes(buf, total, 20 / portTICK_PERIOD_MS);
}

/* An answer, to whoever asked. */
static void scurry_reply(uint8_t kind, const uint8_t *payload, uint16_t len)
{
    if (len > SCURRY_MAX_PAYLOAD) {
        return;
    }
    uint16_t total = 0;
    scurry_frame(kind, payload, len, &total);
    if (scurry_reply_src == SCURRY_SRC_USB) {
        scurry_write_usb(scurry_tx_buf, total);
    } else {
        scurry_ctl_svc_notify_slot(scurry_reply_src - 1, scurry_tx_buf, total);
    }
}

/* An announcement, to everyone who could act on it.
 *
 * Not only to the driver. A controller that is connected but not driving may
 * take the wheel at any moment, and it would take it believing the pointer is
 * wherever it was when it last heard -- which is how both cursors end up moving
 * at once. Nine bytes to every subscriber is cheaper than that bug. */
static void scurry_send(uint8_t kind, const uint8_t *payload, uint16_t len)
{
    if (len > SCURRY_MAX_PAYLOAD) {
        return;
    }
    uint16_t total = 0;
    scurry_frame(kind, payload, len, &total);
    scurry_write_usb(scurry_tx_buf, total);
    for (int i = 0; i < SCURRY_MAX_CONTROLLERS; i++) {
        scurry_ctl_svc_notify_slot(i, scurry_tx_buf, total);
    }
}

static void scurry_send_ack(uint8_t code)
{
    scurry_reply(SCURRY_KIND_ACK, &code, 1);
}

/* Tell the controller where the pointer is. Without this it cannot know whether
 * to swallow local input, because it no longer owns the layout.
 *
 * Repeated while the pointer keeps moving, not only when it crosses. FOCUS is
 * the only thing carrying that decision, so when it was edge-triggered a single
 * frame lost, truncated or mis-framed on the USB stream stranded the
 * controller's flag forever: the Mac kept moving its own cursor and clicking
 * while the dongle drove the same input into a target, and nothing ever
 * repaired it. Repeating makes focus absolute state, the same rule the button
 * bitmask already follows -- the next frame fixes what the last one lost.
 *
 * Driven off the clock rather than a message count because the pointer stream
 * is bursty: a count fires several times a second during a flick and not at all
 * while the hand is still. The clock is read here, on the reader task, rather
 * than from a FreeRTOS timer, so scurry_tx_seq and the USB writes stay
 * single-threaded -- as does the layout the caller just advanced.
 *
 * The log line stays edge-triggered. It shares the pipe with the protocol
 * stream in the other direction, and 2Hz of it forever is noise the controller
 * would have to parse around.
 */
static void scurry_announce_focus(uint8_t node)
{
    int64_t now = esp_timer_get_time();
    bool changed = node != scurry_focus_node;
    if (!changed && now - scurry_focus_sent_us < SCURRY_FOCUS_REPEAT_US) {
        return;
    }
    scurry_focus_node = node;
    scurry_focus_sent_us = now;
    scurry_send(SCURRY_KIND_FOCUS, &node, 1);
    if (changed) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: focus -> node %d", node);
    }
}

static esp_err_t scurry_nvs_save(const uint8_t *buf, size_t len)
{
    nvs_handle_t h;
    esp_err_t err = nvs_open(SCURRY_NVS_NAMESPACE, NVS_READWRITE, &h);
    if (err != ESP_OK) {
        return err;
    }

    /* Skip the write if nothing changed. Flash endurance is not a real concern
       at human rates -- a 67-byte blob across a 24KB wear-levelled partition is
       millions of writes -- but anything that ends up storing per-frame, such
       as a calibration loop, would chew through it. Comparing first costs a
       read and removes the whole class of problem. */
    uint8_t existing[SCURRY_MAX_PAYLOAD];
    size_t existing_len = sizeof(existing);
    if (nvs_get_blob(h, SCURRY_NVS_KEY_LAYOUT, existing, &existing_len) == ESP_OK &&
        existing_len == len && memcmp(existing, buf, len) == 0) {
        nvs_close(h);
        ESP_LOGI(HID_DEMO_TAG, "scurry: layout unchanged, not rewriting flash");
        return ESP_OK;
    }

    err = nvs_set_blob(h, SCURRY_NVS_KEY_LAYOUT, buf, len);
    if (err == ESP_OK) {
        err = nvs_commit(h);
    }
    nvs_close(h);
    return err;
}

/* Restore the stored layout at boot. Absent storage is not an error: a dongle
   that has never been configured simply has nowhere to route yet, and says so
   rather than inventing a layout. */
static void scurry_nvs_load(void)
{
    nvs_handle_t h;
    if (nvs_open(SCURRY_NVS_NAMESPACE, NVS_READONLY, &h) != ESP_OK) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: no stored layout yet");
        return;
    }
    uint8_t buf[SCURRY_MAX_PAYLOAD];
    size_t len = sizeof(buf);
    esp_err_t err = nvs_get_blob(h, SCURRY_NVS_KEY_LAYOUT, buf, &len);
    nvs_close(h);
    if (err != ESP_OK) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: no stored layout yet");
        return;
    }
    int32_t rc = scurry_layout_load(buf, len);
    if (rc != 0) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: stored layout rejected (%ld)", (long)rc);
        return;
    }
    ESP_LOGI(HID_DEMO_TAG, "scurry: layout restored from NVS (%u bytes)", (unsigned)len);
    /* Nothing is connected yet at boot; the layout must not route anywhere. */
    scurry_publish_available();
}

/* Map a scurry node id onto a live BLE connection. Node 0 is the controller's
   own screen and is never transmitted, so node N addresses slot N-1. Reserving
   0 means a zeroed or truncated message cannot address a real target. */
static int scurry_conn_for_node(uint8_t node)
{
    if (node == 0 || node > SCURRY_MAX_HOSTS) {
        return -1;
    }
    uint8_t slot = node - 1;
    return scurry_conn_used[slot] ? (int)scurry_conns[slot] : -1;
}

static void scurry_handle_mouse(const uint8_t *p, uint16_t len)
{
    if (len < 8) {
        return;
    }
    uint8_t buttons = p[0];
    int16_t dx = (int16_t)((uint16_t)p[1] | ((uint16_t)p[2] << 8));
    int16_t dy = (int16_t)((uint16_t)p[3] | ((uint16_t)p[4] << 8));
    int8_t  wheel = (int8_t)p[5];
    int8_t  pan   = (int8_t)p[6];
    /* dx/dy advance the layout engine for screen routing, and relative deltas
       (mapped through the target's input profile) are sent over HID. */

    if (!scurry_layout_ready()) {
        return; /* nowhere to route: drop rather than guess */
    }

    scurry_route_t route;
    if (scurry_layout_advance(dx, dy, &route) != 0) {
        return;
    }

    if (route.crossed) {
        /* Release on the machine being left before the pointer arrives
           anywhere else, or a drag across the boundary strands a held button
           on a machine the user is no longer sitting at. */
        int from_conn = scurry_conn_for_node(route.from);
        if (from_conn >= 0) {
            esp_hidd_send_mouse_report((uint16_t)from_conn, 0, 0, 0, 0, 0);
            /* And every key. A modifier still held when focus moves sticks down
               on a machine nobody is looking at, which is worse than a stuck
               button: a held Cmd or Ctrl changes what every later keystroke
               does over there. */
            uint8_t none[6] = {0};
            esp_hidd_send_keyboard_value((uint16_t)from_conn, 0, none, 0);
        }

        /* Re-anchor. With relative motion the dongle is dead reckoning, and its
           model drifts: the target applies its own pointer acceleration to our
           deltas, and anything else touching that machine moves the pointer
           without telling us. Slamming hard against the arrival edge pins the
           pointer somewhere known -- the target clamps at its own boundary --
           so every crossing starts from a fixed reference instead of
           accumulating error forever. */
        int to_conn = scurry_conn_for_node(route.to);
        if (to_conn >= 0) {
            int16_t sx = 0, sy = 0;
            switch (route.edge) {
            case 0: sx = -20000; break;  /* arriving at the left edge   */
            case 1: sx =  20000; break;  /* ... right                   */
            case 2: sy = -20000; break;  /* ... top                     */
            default: sy = 20000; break;  /* ... bottom                  */
            }
            for (int i = 0; i < 3; i++) {
                esp_hidd_send_mouse_report((uint16_t)to_conn, 0, sx, sy, 0, 0);
            }
            ESP_LOGI(HID_DEMO_TAG, "scurry: re-anchored node %d against edge %d",
                     route.to, route.edge);
        }
    }

    /* Unconditional, and before the node 0 return: a lost FOCUS is as damaging
       coming home as it is leaving. Losing "node 0" leaves the controller
       swallowing input that the dongle no longer transmits, so the pointer
       vanishes entirely. */
    scurry_announce_focus(route.to);

    /* Node 0 is the controller's own screen. Sending anything here would mean
       two pointers moving at once, which must never happen. */
    if (route.to == 0) {
        return;
    }

    int conn = scurry_conn_for_node(route.to);
    if (conn < 0) {
        static uint32_t unrouted = 0;
        if ((unrouted++ % 120) == 0) {
            ESP_LOGW(HID_DEMO_TAG, "scurry: node %d has no connection", route.to);
        }
        return;
    }

    /* Apply this target's profile -- scaling, inversion, scroll direction,
       button swap. The layout decides where input goes; the profile decides
       what it looks like when it arrives. */
    scurry_mouse_t m;
    if (scurry_map_mouse(route.to, buttons, dx, dy, wheel, pan, &m) != 0) {
        return;
    }

    static uint32_t sent = 0;
    if ((sent++ % 120) == 0) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: report -> node %d conn %d d(%d,%d) btn %02x",
                 route.to, conn, m.dx, m.dy, m.buttons);
    }
    esp_hidd_send_mouse_report((uint16_t)conn, m.buttons, m.dx, m.dy, m.wheel, m.pan);
}

static void scurry_handle_key(const uint8_t *p, uint16_t len)
{
    if (len < 8) {
        return;
    }
    /* Keyboard follows the pointer: there is one focus, and typing belongs to
       whichever machine the user is looking at. */
    uint8_t node = scurry_focus_node;
    /* Typing without moving the mouse is a real way to spend a minute, and a
       stale focus flag lands those keystrokes on both machines just as it does
       clicks. Refresh here too, or the repair only ever arrives once the hand
       goes back to the mouse. */
    scurry_announce_focus(node);
    if (node == 0) {
        return; /* the controller's own screen handles its own keys */
    }
    int conn = scurry_conn_for_node(node);
    if (conn < 0) {
        return;
    }

    uint8_t mods = scurry_map_modifiers(node, p[0]);

    /* Compact the held keys. esp_hidd_send_keyboard_value takes a count rather
       than a fixed array, and a zero in the middle is an empty slot, not a
       keycode -- passing it through would report a phantom key. */
    uint8_t keys[6] = {0};
    uint8_t held = 0;
    for (int i = 0; i < 6; i++) {
        if (p[2 + i] != 0) {
            keys[held++] = p[2 + i];
        }
    }

    static uint32_t sent = 0;
    if ((sent++ % 30) == 0) {
        ESP_LOGI(HID_DEMO_TAG, "scurry: keys -> node %d mods %02x->%02x held %d",
                 node, p[0], mods, held);
    }
    esp_hidd_send_keyboard_value((uint16_t)conn, mods, keys, held);
}

static void scurry_send_config(void)
{
    uint8_t buf[SCURRY_MAX_PAYLOAD];
    int32_t n = scurry_layout_save(buf, sizeof(buf));
    if (n < 0) {
        /* Not configured yet: an empty config is a valid answer, and lets the
           controller distinguish "none stored" from "link is broken". */
        uint8_t empty = 0;
        scurry_reply(SCURRY_KIND_CONFIG, &empty, 1);
        return;
    }
    scurry_reply(SCURRY_KIND_CONFIG, buf, (uint16_t)n);
}

static void scurry_send_status(void)
{
    uint8_t buf[1 + SCURRY_MAX_HOSTS * 8];
    buf[0] = SCURRY_MAX_HOSTS;
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        uint8_t *e = &buf[1 + i * 8];
        e[0] = (uint8_t)i;
        e[1] = scurry_conn_used[i] ? 1 : 0;
        memcpy(&e[2], scurry_conn_bda[i], 6);
    }
    scurry_reply(SCURRY_KIND_STATUS, buf, sizeof(buf));
}

/* Re-resolve every live connection against the current layout.
 *
 * The pin lookup happens when a machine connects, so connections established
 * before a layout arrived keep whatever slot they were given in the order they
 * turned up. Editing the layout while machines are connected -- which is the
 * normal case, since that is when you can see what needs fixing -- would
 * otherwise leave the table disagreeing with the config it was just given, and
 * the pointer going left to the machine that should have been on the right.
 */
static void scurry_reassign_nodes(void)
{
    uint16_t      old_conn[SCURRY_MAX_HOSTS];
    bool          old_used[SCURRY_MAX_HOSTS];
    esp_bd_addr_t old_bda[SCURRY_MAX_HOSTS];
    memcpy(old_conn, scurry_conns, sizeof(old_conn));
    memcpy(old_used, scurry_conn_used, sizeof(old_used));
    memcpy(old_bda, scurry_conn_bda, sizeof(old_bda));

    memset(scurry_conn_used, 0, sizeof(scurry_conn_used));
    memset(scurry_conns, 0, sizeof(scurry_conns));
    memset(scurry_conn_bda, 0, sizeof(scurry_conn_bda));

    /* Pinned machines first, so an unpinned one cannot take a seat that is
       reserved for somebody else. */
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (!old_used[i]) {
            continue;
        }
        int32_t node = scurry_layout_node_for_address((const uint8_t *)old_bda[i]);
        if (node > 0 && node <= SCURRY_MAX_HOSTS && !scurry_conn_used[node - 1]) {
            int idx = (int)node - 1;
            scurry_conn_used[idx] = true;
            scurry_conns[idx] = old_conn[i];
            memcpy(scurry_conn_bda[idx], old_bda[i], sizeof(esp_bd_addr_t));
            old_used[i] = false;
            ESP_LOGI(HID_DEMO_TAG, "scurry: reassigned %02x:%02x:%02x:%02x:%02x:%02x to node %d",
                     old_bda[i][0], old_bda[i][1], old_bda[i][2],
                     old_bda[i][3], old_bda[i][4], old_bda[i][5], (int)node);
        }
    }

    /* Then whatever is left, into whatever is free. */
    for (int i = 0; i < SCURRY_MAX_HOSTS; i++) {
        if (!old_used[i]) {
            continue;
        }
        for (int j = 0; j < SCURRY_MAX_HOSTS; j++) {
            if (!scurry_conn_used[j]) {
                scurry_conn_used[j] = true;
                scurry_conns[j] = old_conn[i];
                memcpy(scurry_conn_bda[j], old_bda[i], sizeof(esp_bd_addr_t));
                ESP_LOGI(HID_DEMO_TAG, "scurry: %02x:%02x:%02x:%02x:%02x:%02x is node %d (unpinned)",
                         old_bda[i][0], old_bda[i][1], old_bda[i][2],
                         old_bda[i][3], old_bda[i][4], old_bda[i][5], j + 1);
                break;
            }
        }
    }
    scurry_publish_available();
}

static void scurry_handle_set_config(const uint8_t *p, uint16_t len)
{
    /* Validate before storing. scurry_layout_load runs the same checks the
       controller's tests cover -- overlaps, duplicate nodes, a missing local
       screen -- so an unusable layout can never reach NVS and brick routing
       across a reboot. */
    int32_t rc = scurry_layout_load(p, len);
    if (rc != 0) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: rejected layout (%ld)", (long)rc);
        scurry_send_ack(SCURRY_ACK_INVALID_LAYOUT);
        return;
    }
    if (scurry_nvs_save(p, len) != ESP_OK) {
        scurry_send_ack(SCURRY_ACK_STORAGE_FAILED);
        return;
    }
    ESP_LOGI(HID_DEMO_TAG, "scurry: layout accepted (%u bytes)", (unsigned)len);
    /* Machines already connected were seated before this layout existed. */
    scurry_reassign_nodes();
    scurry_send_ack(SCURRY_ACK_OK);
}

/* Presses that open the pairing window, and how long it stays open.
 *
 * Three, not one or two: BOOT is the button people mash by reflex when a flash
 * goes wrong, and the thing behind it authorises a device that can type on
 * every machine here. It should take an act nobody performs by accident. */
#define SCURRY_PAIR_PRESSES 3
#define SCURRY_PAIR_WINDOW_S 60

/* The button carries three meanings now, told apart by how many presses
 * arrive in one burst. They are ordered by consequence, and so is the effort:
 * the more a press can cost you, the more of them it takes.
 *
 * One turns the carousel -- identity, links, back again. It has to stay that
 * harmless, because a single press is exactly what somebody does to an
 * unfamiliar button.
 *
 * Two summons the Bluetooth address, which is read-only and merely a thing you
 * came to look up.
 *
 * Three opens the pairing window. With a screen fitted that is no longer the
 * whole ceremony -- the peer is shown six digits it must confirm -- but the
 * press is still what asserts that whoever turns up next is the owner, and
 * that assertion is worth exactly as much as physical access to the dongle.
 * Which is the same thing the cable was worth when it was the only path. */
static void scurry_on_button(int presses)
{
    if (presses == 1) {
        scurry_display_next();
        return;
    }
    if (presses == 2) {
        scurry_display_show_mac();
        return;
    }
    if (presses < SCURRY_PAIR_PRESSES) {
        return;
    }
    if (scurry_ctl_svc_pairing_remaining() > 0) {
        /* A second triple press is the way out, for a window opened by mistake
           or by somebody else. Waiting out the timeout would be the only other
           option and it is a long minute if you know you have erred. */
        scurry_ctl_svc_close_pairing();
        return;
    }
    scurry_ctl_svc_open_pairing(SCURRY_PAIR_WINDOW_S);
}

/* Report the wireless link's state: whether a controller is live, whether one
   is pinned, and how long any pairing window has left. */
static void scurry_send_wireless(void)
{
    /* Nine bytes of header, then one address per authorised controller. */
    uint8_t buf[9 + SCURRY_MAX_CONTROLLERS * 6] = {0};
    esp_bd_addr_t bda;
    /* Bit 0: a wireless controller has the wheel. Bit 1: the cable does. */
    if (scurry_driver == SCURRY_SRC_USB) {
        buf[0] = 0x02;
    } else if (scurry_driver > 0) {
        int slot = scurry_driver - 1;
        if (scurry_ctl_svc_slot_ready(slot)) {
            buf[0] = 0x01;
        }
        if (scurry_ctl_svc_slot_bda(slot, bda)) {
            memcpy(&buf[1], bda, 6);
        }
    }
    uint32_t left = scurry_ctl_svc_pairing_remaining();
    buf[7] = left > 255 ? 255 : (uint8_t)left;

    int n = scurry_ctl_svc_pin_count();
    buf[8] = (uint8_t)n;
    for (int i = 0; i < n; i++) {
        scurry_ctl_svc_pin_at(i, bda);
        memcpy(&buf[9 + i * 6], bda, 6);
    }
    scurry_reply(SCURRY_KIND_WIRELESS, buf, (uint16_t)(9 + n * 6));
}

/* Open a pairing window, or forget the controller entirely.
 *
 * Deliberately refused over the air. Authorising a new controller is exactly
 * the power an attacker would want, so it is granted only through the cable --
 * which means it still takes physical access, as it did when the cable was the
 * only path at all. */
static void scurry_handle_set_wireless(const uint8_t *p, uint16_t len)
{
    if (len < 1) {
        scurry_send_ack(SCURRY_ACK_BAD_REQUEST);
        return;
    }
    if (scurry_reply_src != SCURRY_SRC_USB) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: refusing to change pairing over the wireless link");
        scurry_send_ack(SCURRY_ACK_NOT_PERMITTED);
        return;
    }
    switch (p[0]) {
    case SCURRY_WIRELESS_FORGET:
        scurry_ctl_svc_forget();
        scurry_controllers_reset();
        scurry_send_ack(SCURRY_ACK_OK);
        break;
    case SCURRY_WIRELESS_PAIR: {
        uint32_t seconds = (len >= 2 && p[1] > 0) ? p[1] : 60;
        scurry_ctl_svc_open_pairing(seconds);
        scurry_send_ack(SCURRY_ACK_OK);
        break;
    }
    default:
        scurry_send_ack(SCURRY_ACK_BAD_REQUEST);
        break;
    }
}

/* Say which dongle this is: the advertised name, and the address it was
   derived from. Both are computed at boot; neither is stored. */
static void scurry_send_identity(void)
{
    /* The wire field is exactly this buffer, NUL padding included. */
    _Static_assert(sizeof(HIDD_DEVICE_NAME) == 16,
                   "the IDENTITY name field is 16 bytes; see scurry-proto NAME_LEN");
    uint8_t buf[sizeof(HIDD_DEVICE_NAME) + 6] = {0};
    memcpy(buf, HIDD_DEVICE_NAME, sizeof(HIDD_DEVICE_NAME));
    memcpy(&buf[sizeof(HIDD_DEVICE_NAME)], scurry_mac, sizeof(scurry_mac));
    scurry_reply(SCURRY_KIND_IDENTITY, buf, sizeof(buf));
}

/* Report what is running, and whether it can be replaced. The controller asks
   this before it decides anything: an older build with a single app slot says
   so here rather than failing a third of the way through a transfer. */
static void scurry_send_firmware(void)
{
    uint8_t buf[1 + 32] = {0};
    buf[0] = (uint8_t)((scurry_ota_supported() ? 1 : 0) |
                       (scurry_ota_pending_verify() ? 2 : 0));
    const char *v = scurry_ota_running_version();
    size_t n = strnlen(v, 32);
    memcpy(buf + 1, v, n);
    scurry_reply(SCURRY_KIND_FIRMWARE, buf, sizeof(buf));
}

static void scurry_send_ota_status(void)
{
    uint8_t buf[5];
    uint32_t received = 0;
    uint8_t state = 0;
    scurry_ota_progress(&received, &state);
    buf[0] = (uint8_t)(received & 0xFF);
    buf[1] = (uint8_t)((received >> 8) & 0xFF);
    buf[2] = (uint8_t)((received >> 16) & 0xFF);
    buf[3] = (uint8_t)((received >> 24) & 0xFF);
    buf[4] = state;
    scurry_reply(SCURRY_KIND_OTA_STATUS, buf, sizeof(buf));
}

/* Writing firmware is held to at least the standard that authorising a
   controller already is, and for the same reason turned up one notch: a
   controller that can type is a live compromise, one that can flash is a
   permanent one. Over the cable means somebody is standing here. Over the air
   means they were, once, and pinned this controller then. Anything else is
   refused outright rather than merely misunderstood, which is what separates
   NOT_PERMITTED from BAD_REQUEST. */
static bool scurry_ota_source_allowed(void)
{
    if (scurry_reply_src == SCURRY_SRC_USB) {
        return true;
    }
    int slot = scurry_reply_src - 1;
    esp_bd_addr_t bda;
    return slot >= 0 && scurry_ctl_svc_slot_bda(slot, bda) &&
           scurry_ctl_svc_is_pinned(bda);
}

static void scurry_handle_ota_begin(const uint8_t *p, uint16_t len)
{
    if (!scurry_ota_source_allowed()) {
        ESP_LOGW(HID_DEMO_TAG, "scurry: refusing a firmware image from an unauthorised source");
        scurry_send_ack(SCURRY_ACK_NOT_PERMITTED);
        return;
    }
    if (len < 4 + 32) {
        scurry_send_ack(SCURRY_ACK_BAD_REQUEST);
        return;
    }
    uint32_t total = (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
                     ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
    scurry_send_ack(scurry_ota_begin(total, p + 4));
}

static void scurry_handle_ota_data(const uint8_t *p, uint16_t len)
{
    if (!scurry_ota_source_allowed()) {
        scurry_send_ack(SCURRY_ACK_NOT_PERMITTED);
        return;
    }
    if (len < 4) {
        scurry_send_ack(SCURRY_ACK_BAD_REQUEST);
        return;
    }
    uint32_t off = (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
                   ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
    uint8_t rc = scurry_ota_write(off, p + 4, (size_t)(len - 4));
    if (rc != SCURRY_ACK_OK) {
        scurry_send_ack(rc);
        return;
    }
    /* The reply to a chunk is the progress, not a bare ack: it is the flow
       control, and it costs nothing to make it say something useful. */
    scurry_send_ota_status();
}

/* Long enough for the ack to reach the controller and for a person to read
   "done" on the screen. A reboot inside the handler would cut the reply off
   mid-write and leave the controller reporting a failure for an update that
   in fact succeeded. */
#define SCURRY_OTA_REBOOT_MS 1500

static void scurry_ota_reboot(void *arg)
{
    (void)arg;
    esp_restart();
}

static void scurry_handle_ota_end(void)
{
    if (!scurry_ota_source_allowed()) {
        scurry_send_ack(SCURRY_ACK_NOT_PERMITTED);
        return;
    }
    uint8_t rc = scurry_ota_end();
    scurry_send_ack(rc);
    if (rc != SCURRY_ACK_OK) {
        return;
    }
    const esp_timer_create_args_t args = {
        .callback = scurry_ota_reboot,
        .name = "scurry_ota_boot",
    };
    esp_timer_handle_t t;
    if (esp_timer_create(&args, &t) == ESP_OK) {
        esp_timer_start_once(t, SCURRY_OTA_REBOOT_MS * 1000);
    } else {
        esp_restart();
    }
}

static void scurry_handle(uint8_t kind, uint16_t seq, const uint8_t *payload, uint16_t len,
                          int src)
{
    scurry_reply_src = src;

    /* Input is gated on being the driver; queries are not. Anyone authorised
       may ask what the layout is or push a new one -- only one of them may move
       the pointer, or a laptop on the cable and a phone on the radio would both
       feed the same layout and fight over it.

       Only the pointer stream is sequence-gated. Control messages are rare and
       must not be dropped for arriving out of order behind a burst of motion. */
    if (kind == SCURRY_KIND_MOUSE) {
        if (!scurry_claim(src) || !scurry_seq_accept(src, seq)) {
            return;
        }
        scurry_handle_mouse(payload, len);
        return;
    }
    if (kind == SCURRY_KIND_KEY) {
        if (!scurry_claim(src) || !scurry_seq_accept(src, seq)) {
            return;
        }
        scurry_handle_key(payload, len);
        return;
    }

    switch (kind) {
    case SCURRY_KIND_PING:
        scurry_reply(SCURRY_KIND_PONG, NULL, 0);
        break;
    case SCURRY_KIND_GET_CONFIG:
        scurry_send_config();
        break;
    case SCURRY_KIND_SET_CONFIG:
        scurry_handle_set_config(payload, len);
        break;
    case SCURRY_KIND_GET_STATUS:
        scurry_send_status();
        break;
    case SCURRY_KIND_GET_WIRELESS:
        scurry_send_wireless();
        break;
    case SCURRY_KIND_SET_WIRELESS:
        scurry_handle_set_wireless(payload, len);
        break;
    case SCURRY_KIND_GET_FIRMWARE:
        scurry_send_firmware();
        break;
    case SCURRY_KIND_GET_IDENTITY:
        scurry_send_identity();
        break;
    case SCURRY_KIND_OTA_BEGIN:
        scurry_handle_ota_begin(payload, len);
        break;
    case SCURRY_KIND_OTA_DATA:
        scurry_handle_ota_data(payload, len);
        break;
    case SCURRY_KIND_OTA_END:
        scurry_handle_ota_end();
        break;
    case SCURRY_KIND_OTA_ABORT:
        scurry_ota_abort();
        scurry_send_ack(SCURRY_ACK_OK);
        break;
    default:
        ESP_LOGD(HID_DEMO_TAG, "scurry: unhandled kind 0x%02x", kind);
        scurry_send_ack(SCURRY_ACK_BAD_REQUEST);
        break;
    }
}

/* Frame reassembly for one transport.
 *
 * Both the cable and the wireless link deliver a byte stream, not messages: USB
 * reads land in whatever chunks the host writes, and a BLE write is bounded by
 * the negotiated MTU, which no config payload fits inside. One of these per
 * transport, because interleaving two streams into one buffer would splice
 * frames together. */
typedef struct {
    uint8_t buf[SCURRY_HEADER_LEN + SCURRY_MAX_PAYLOAD];
    size_t filled;
} scurry_framer_t;

static void scurry_framer_feed(scurry_framer_t *f, const uint8_t *data, size_t len, int src)
{
    while (len > 0) {
        size_t room = sizeof(f->buf) - f->filled;
        if (room == 0) {
            /* No parsable frame in a full buffer: drop it rather than wedge
               with nowhere to put the next byte. */
            f->filled = 0;
            room = sizeof(f->buf);
        }
        size_t take = len < room ? len : room;
        memcpy(f->buf + f->filled, data, take);
        f->filled += take;
        data += take;
        len -= take;

        size_t off = 0;
        while (f->filled - off >= SCURRY_HEADER_LEN) {
            const uint8_t *h = f->buf + off;
            /* Resynchronise a byte at a time on the magic. A dropped or
               spurious byte otherwise desynchronises the stream permanently. */
            if (h[0] != SCURRY_MAGIC || h[1] != SCURRY_VERSION) {
                off++;
                continue;
            }
            uint16_t flen = (uint16_t)h[6] | ((uint16_t)h[7] << 8);
            if (flen > SCURRY_MAX_PAYLOAD) {
                off++; /* corrupt: treat as a false magic rather than trusting it */
                continue;
            }
            if (f->filled - off < (size_t)SCURRY_HEADER_LEN + flen) {
                break; /* payload still in flight */
            }
            uint16_t seq = (uint16_t)h[4] | ((uint16_t)h[5] << 8);
            scurry_handle(h[2], seq, h + SCURRY_HEADER_LEN, flen, src);
            off += SCURRY_HEADER_LEN + flen;
        }

        if (off > 0) {
            memmove(f->buf, f->buf + off, f->filled - off);
            f->filled -= off;
        }
    }
}

/* One per source. Two controllers writing at once are two byte streams, and
   reassembling them into one buffer would splice a frame out of halves neither
   of them sent. */
static scurry_framer_t scurry_framers[SCURRY_SRC_COUNT];

/* A controller has gone. Release the wheel and forget its stream.
 *
 * Holding either would punish whoever comes next: the replacement would wait
 * out the handover delay for nothing, and its first frames would be rejected as
 * stragglers behind a departed peer's sequence numbers. */
static void scurry_controller_gone(const esp_bd_addr_t bda)
{
    for (int i = 0; i < SCURRY_MAX_CONTROLLERS; i++) {
        esp_bd_addr_t held;
        if (scurry_ctl_svc_slot_bda(i, held) && memcmp(held, bda, sizeof(esp_bd_addr_t)) == 0) {
            if (scurry_driver == SCURRY_SRC_BLE(i)) {
                scurry_driver = -1;
            }
            scurry_seq[SCURRY_SRC_BLE(i)].seen = false;
            scurry_seq[SCURRY_SRC_BLE(i)].rejected = 0;
            scurry_framers[SCURRY_SRC_BLE(i)].filled = 0;
            return;
        }
    }
}

/* Reset all wireless controller stream state after a forget. */
static void scurry_controllers_reset(void)
{
    if (scurry_driver > SCURRY_SRC_USB) {
        scurry_driver = -1;
    }
    for (int i = 0; i < SCURRY_MAX_CONTROLLERS; i++) {
        scurry_seq[SCURRY_SRC_BLE(i)].seen = false;
        scurry_seq[SCURRY_SRC_BLE(i)].rejected = 0;
        scurry_framers[SCURRY_SRC_BLE(i)].filled = 0;
    }
}

static bool scurry_any_ble_controller(void)
{
    esp_bd_addr_t bda;
    for (int i = 0; i < SCURRY_MAX_CONTROLLERS; i++) {
        if (scurry_ctl_svc_slot_bda(i, bda)) {
            return true;
        }
    }
    return false;
}

/* Bytes the wireless controller has written, waiting for the reader task.
 *
 * The GATT write callback runs on the Bluedroid task. Handling a frame there
 * would put a second thread on the layout engine -- which is documented as
 * single-threaded, holds the pointer position in a static, and is reached from
 * the reader task on every mouse message -- and on the shared transmit buffer
 * and sequence counter. So the callback only hands the bytes over, and every
 * frame from either transport is still parsed and acted on by one task. */
/* The largest single GATT write the control characteristic accepts. */
#define CTL_RX_MAX 244
static RingbufHandle_t scurry_ble_rb;

static void scurry_ble_rx(int slot, const uint8_t *data, uint16_t len)
{
    if (scurry_ble_rb == NULL || len == 0 || len > CTL_RX_MAX) {
        return;
    }
    /* The slot travels with the bytes. A byte-buffer ring would run adjacent
       writes together and lose that boundary, so the ring holds discrete items
       and each carries its own one-byte header. */
    uint8_t item[1 + CTL_RX_MAX];
    item[0] = (uint8_t)slot;
    memcpy(&item[1], data, len);
    /* No wait: the pointer stream must not block the Bluetooth task, and a
       dropped mouse frame is repaired by the next one. */
    if (xRingbufferSend(scurry_ble_rb, item, len + 1, 0) != pdTRUE) {
        static uint32_t dropped = 0;
        if ((dropped++ % 100) == 0) {
            ESP_LOGW(HID_DEMO_TAG, "scurry: wireless receive buffer full, dropping");
        }
    }
}

void scurry_reader_task(void *pvParameters)
{
    usb_serial_jtag_driver_config_t cfg = USB_SERIAL_JTAG_DRIVER_CONFIG_DEFAULT();
    cfg.rx_buffer_size = 1024;
    cfg.tx_buffer_size = 1024;
    if (usb_serial_jtag_driver_install(&cfg) != ESP_OK) {
        ESP_LOGE(HID_DEMO_TAG, "scurry: usb_serial_jtag driver install failed");
        vTaskDelete(NULL);
        return;
    }
    scurry_usb_ready = true;
    ESP_LOGI(HID_DEMO_TAG, "scurry: reading protocol v%d from USB Serial/JTAG", SCURRY_VERSION);

    static uint8_t chunk[256];
    while (1) {
        scurry_ota_tick();

        /* Availability changes are published from the Bluetooth task and
           applied here, so only one task ever mutates the layout. It also
           rescues the pointer when the machine it was standing on goes away:
           without that it stays parked there, every report is addressed to a
           connection that no longer exists, and input dies with nothing on
           screen to say why. */
        scurry_route_t settled;
        if (scurry_layout_settle(&settled) == 1) {
            ESP_LOGW(HID_DEMO_TAG, "scurry: node %d went away under the pointer; coming home",
                     settled.from);
            /* No release to send: the machine is gone. Its host drops held
               buttons and keys when the link does. */
            scurry_announce_focus(settled.to);
        }

        /* Never wait less than one tick so the idle task is never starved and
           the task watchdog cannot fire. With CONFIG_FREERTOS_HZ=1000 a 1ms
           wait when a BLE controller is connected (2ms otherwise) keeps BLE
           RX latency low while still waking immediately on USB bytes. */
        TickType_t wait = pdMS_TO_TICKS(scurry_any_ble_controller() ? 1 : 2);
        int n = usb_serial_jtag_read_bytes(chunk, sizeof(chunk), wait > 0 ? wait : 1);
        if (n > 0) {
            scurry_framer_feed(&scurry_framers[SCURRY_SRC_USB], chunk, (size_t)n,
                               SCURRY_SRC_USB);
        }

        if (scurry_ble_rb != NULL) {
            /* Drain all queued BLE items per iteration (capped so a heavy
               wireless burst cannot starve USB reads or housekeeping). */
            for (int drained = 0; drained < 32; drained++) {
                size_t got = 0;
                uint8_t *item = (uint8_t *)xRingbufferReceive(scurry_ble_rb, &got, 0);
                if (item == NULL) {
                    break;
                }
                if (got >= 2) {
                    int slot = item[0];
                    if (slot >= 0 && slot < SCURRY_MAX_CONTROLLERS) {
                        /* A controller must not also hold a target slot: it
                           connected as an ordinary central and was seated as
                           one before it said what it was. Idempotent, so this
                           costs a few memcmps once and nothing after. */
                        esp_bd_addr_t bda;
                        if (scurry_ctl_svc_slot_bda(slot, bda)) {
                            scurry_conn_remove(bda);
                        }
                        scurry_framer_feed(&scurry_framers[SCURRY_SRC_BLE(slot)], item + 1,
                                           got - 1, SCURRY_SRC_BLE(slot));
                    }
                }
                vRingbufferReturnItem(scurry_ble_rb, item);
            }
        }
    }
}


_Static_assert(SCURRY_MAX_HOSTS == SCURRY_DISPLAY_MAX_NODES,
               "the link screen draws one row per host slot");

/* Gather everything the screens show, in one pass.
 *
 * Runs on the display task rather than being pushed from the BLE callbacks.
 * Pushing would put I2C writes -- which block for milliseconds -- inside the
 * Bluedroid callback thread, and a stall there costs connection events and so
 * costs pointer latency. The screen is the last thing that should be allowed
 * to slow the mouse down.
 *
 * Nothing is locked. Every field is a single aligned load of something a
 * callback stores with a single aligned store, and the worst a race can
 * produce is one 200ms frame showing a slot that has just this instant gone
 * away. A mutex shared with the pointer path would be a real cost paid for a
 * stale pixel. */
static void scurry_display_poll(scurry_display_state_t *out)
{
    out->name = HIDD_DEVICE_NAME;
    memcpy(out->mac, scurry_mac, sizeof(out->mac));

    out->links = scurry_conn_count();
    out->max_links = SCURRY_MAX_HOSTS;
    out->focus_node = scurry_focus_node;
    for (int i = 0; i < SCURRY_DISPLAY_MAX_NODES; i++) {
        out->node_up[i] = scurry_conn_used[i];
        /* The last two bytes only: four hex digits is what fits beside a node
           number, and the tail is the half that differs between machines --
           the head is an OUI shared by every board from the same vendor. */
        out->node_tail[i][0] = scurry_conn_bda[i][4];
        out->node_tail[i][1] = scurry_conn_bda[i][5];

        out->node_name[i][0] = '\0';
        if (out->node_up[i]) {
            scurry_layout_name_for_node((uint8_t)(i + 1), (uint8_t *)out->node_name[i],
                                        sizeof(out->node_name[i]));
        }
    }

    out->driver = scurry_driver;
    out->pairing_left_s = scurry_ctl_svc_pairing_remaining();
    out->passkey_valid = scurry_passkey_valid;
    out->passkey = scurry_passkey;

    uint32_t received = 0;
    scurry_ota_progress(&received, &out->ota_state);
    out->ota_percent = scurry_ota_percent();
}

void app_main(void)
{
    esp_err_t ret;

    // Initialize NVS.
    ret = nvs_flash_init();
    if (ret == ESP_ERR_NVS_NO_FREE_PAGES || ret == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        ret = nvs_flash_init();
    }
    ESP_ERROR_CHECK( ret );

    /* Before anything can advertise it. Reads efuse, so it is safe this early. */
    scurry_make_device_name();

    /* NVS is up by now, so the stored layout can be restored before the first
       pointer message could possibly arrive. */
    scurry_nvs_load();

    ESP_ERROR_CHECK(esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT));

    esp_bt_controller_config_t bt_cfg = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
    ret = esp_bt_controller_init(&bt_cfg);
    if (ret) {
        ESP_LOGE(HID_DEMO_TAG, "%s initialize controller failed", __func__);
        return;
    }

    ret = esp_bt_controller_enable(ESP_BT_MODE_BLE);
    if (ret) {
        ESP_LOGE(HID_DEMO_TAG, "%s enable controller failed", __func__);
        return;
    }

    ret = esp_bluedroid_init();
    if (ret) {
        ESP_LOGE(HID_DEMO_TAG, "%s init bluedroid failed", __func__);
        return;
    }

    ret = esp_bluedroid_enable();
    if (ret) {
        ESP_LOGE(HID_DEMO_TAG, "%s init bluedroid failed", __func__);
        return;
    }

    bool ble_ok = true;
    if ((ret = esp_hidd_profile_init()) != ESP_OK) {
        ESP_LOGE(HID_DEMO_TAG, "%s init hidd profile failed", __func__);
        ble_ok = false;
    }

    ///register the callback function to the gap module
    if (esp_ble_gap_register_callback(gap_event_handler) != ESP_OK) {
        ESP_LOGE(HID_DEMO_TAG, "%s register gap callback failed", __func__);
        ble_ok = false;
    }
    if (esp_hidd_register_callbacks(hidd_event_callback) != ESP_OK) {
        ESP_LOGE(HID_DEMO_TAG, "%s register hidd callbacks failed", __func__);
        ble_ok = false;
    }

    /* The wireless control link. Experimental: the cable remains the
       configuration path, the fallback, and the only way to authorise a
       controller.

       After esp_hidd_register_callbacks, not before: that is what installs the
       GATTS callback, and an app registered ahead of it has its registration
       event delivered to nobody -- the service then silently never exists. */
    scurry_ble_rb = xRingbufferCreate(2048, RINGBUF_TYPE_NOSPLIT);
    if (scurry_ble_rb == NULL) {
        ESP_LOGE(HID_DEMO_TAG, "scurry: no memory for the wireless receive buffer");
        ble_ok = false;
    }
    scurry_ctl_svc_init(scurry_ble_rx);
    /* Ask for a large MTU so a config reply is a handful of notifications
       rather than dozens. Hosts negotiate downwards; macOS settles near 185. */
    esp_ble_gatt_set_local_mtu(247);
    if (esp_ble_gatts_app_register(SCURRY_CTL_APP_ID) != ESP_OK) {
        ESP_LOGE(HID_DEMO_TAG, "scurry: could not register the control service");
        ble_ok = false;
    }
    scurry_ble_init_ok = ble_ok;

    /* set the security iocap & auth_req & key size & init key response key parameters to the stack*/
    esp_ble_auth_req_t auth_req = ESP_LE_AUTH_BOND;     //bonding with peer device after authentication
    esp_ble_io_cap_t iocap = ESP_IO_CAP_NONE;           //set the IO capability to No output No input
    uint8_t key_size = 16;      //the key size should be 7~16 bytes
    uint8_t init_key = ESP_BLE_ENC_KEY_MASK | ESP_BLE_ID_KEY_MASK;
    uint8_t rsp_key = ESP_BLE_ENC_KEY_MASK | ESP_BLE_ID_KEY_MASK;
    esp_ble_gap_set_security_param(ESP_BLE_SM_AUTHEN_REQ_MODE, &auth_req, sizeof(uint8_t));
    esp_ble_gap_set_security_param(ESP_BLE_SM_IOCAP_MODE, &iocap, sizeof(uint8_t));
    esp_ble_gap_set_security_param(ESP_BLE_SM_MAX_KEY_SIZE, &key_size, sizeof(uint8_t));
    /* If your BLE device act as a Slave, the init_key means you hope which types of key of the master should distribute to you,
    and the response key means which key you can distribute to the Master;
    If your BLE device act as a master, the response key means you hope which types of key of the slave should distribute to you,
    and the init key means which key you can distribute to the slave. */
    esp_ble_gap_set_security_param(ESP_BLE_SM_SET_INIT_KEY, &init_key, sizeof(uint8_t));
    esp_ble_gap_set_security_param(ESP_BLE_SM_SET_RSP_KEY, &rsp_key, sizeof(uint8_t));

    xTaskCreate(&scurry_reader_task, "scurry_rx", 4096, NULL, 5, NULL);
    scurry_button_start(SCURRY_BUTTON_GPIO, scurry_on_button);

    /* Last, because every value it puts on the glass has to exist first. A
       board without a panel logs one line and carries on headless -- the same
       image is flashed to both, and losing the mouse because a screen is
       missing would be a poor trade for a status readout. */
    scurry_display_start(scurry_display_poll);

    /* Same snapshot as the display, for when the glass cannot be seen. A
       board whose LED cannot be driven runs dark rather than not at all. */
    scurry_led_start(scurry_display_poll);

    /* If this image arrived over the wire it is on probation until it has
       stayed up a while and core subsystems (BLE, HID, USB) came up cleanly. */
    scurry_ota_start_self_check(scurry_subsystems_healthy);
}
