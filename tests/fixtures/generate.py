#!/usr/bin/env python3
"""Generate a synthetic primary REGF hive without a Windows installation.
SPDX-License-Identifier: MIT
All addresses, keys and metadata below are artificial test vectors.
"""
from argparse import ArgumentParser
from pathlib import Path
from struct import pack, pack_into, unpack_from

A, B = '102030405060', '102030405061'
P, Q = '223344556677', '223344556688'
S = 'c234567890ab'
K = bytes(range(16))


def value(name, data, kind=3):
    if kind == 4:
        data = pack('<I', data)
    if kind == 11:
        data = pack('<Q', data)
    return name, data, kind


def le(address, key=K, static=False):
    return [
        value('Address', int(address, 16), 11), value('AddressType', int(static), 4),
        value('lTk', key), value('IRK', K), value('CSRK', K), value('CSRKInbound', K),
        value('EDIV', 4660, 4), value('ERand', 0x0102030405060708, 11),
        value('KeyLength', 16, 4), value('Authenticated', 1, 4), value('AuthReq', 4, 4)
    ]


def control(adapters):
    tree = adapters
    for name in ('Keys', 'Parameters', 'BTHPORT', 'Services'):
        tree = {name: tree}
    return tree


tree = {
    'sElEcT': [value('CURRENT', 2, 4), value('Default', 1, 4)],
    'ControlSet001': control({A: [value('aa1122334455', K[::-1])]}),
    'ControlSet002': control({
        A: {
            '': [value('CentralIRK', K[::-1]), value(P, K), value(Q, K)],
            P: le(P),
            '400000000001': le(P)[:2] + [value('IRK', K)],
            '400000000002': le(S, static=True),
            '400000000003': le(S, K[::-1], static=True),
            '400000000004': le('d234567890ab', static=True),
            'e234567890ab': le('e234567890ab', static=True)[1:],
        },
        B: {'': [value(P, K)], '334455667788': le('334455667788')},
    }),
}

tree['ControlSet002']['Services']['BTHPORT']['Parameters']['Devices'] = {
    P: [value('Name', b'Desk Keyboard\0')],
    Q: [value('Name', '蓝牙耳机'.encode('utf-16le') + b'\0\0')],
    '400000000004': [value('LEName', b'Travel Mouse\0')],
    'e234567890ab': [value('Name', b'bad\n[LinkKey]\0')],
    'aabbccddeeff': [value('Name', b'Unpaired scan result\0')],
}

parser = ArgumentParser()
parser.add_argument('--identity-fixture', type=Path, metavar='FILE',
                    help='write the incomplete BLE identity test hive instead')
output = parser.parse_args().identity_fixture
if output is not None:
    # Same high bits, different evidence. The first device has an RPA alias.
    X, Y, Z = 'ff1122334401', 'ff1122334402', 'ff1122334403'
    W, V = 'ff1122334404', 'ff1122334405'
    alias = '400000000004'
    tree['ControlSet002'] = control({A: {
        alias: [v for v in le(X) if v[0] != 'AddressType'],
        Y: [v for v in le(Y) if v[0] not in ('AddressType', 'IRK')],
        Z: le(Z)[2:],
        W: le(W)[2:],
        V: le(V)[2:],
    }})
    tree['ControlSet002']['Services']['BTHPORT']['Parameters']['Devices'] = {
        X: [value('Name', b'Test Keyboard\0'), value('leAddressTYPE', 1, 4),
            value('Address', int(X, 16), 11)],
        alias: [value('AddressType', K)],
        Y: [value('Name', b'Test Keyboard\0'), value('LEAddressType', 0, 4)],
        Z: [value('LEAddressType', 1, 4)],
        W: [value('Name', b'PnP Keyboard\0'), value('LEAddressType', 1, 4)],
        V: [value('Name', b'Conflict Keyboard\0'), value('LEAddressType', 1, 4)],
    }

    def pnp_instance(adapter, mac, address_type):
        unique_id = f'Dev_{adapter}_{mac}'.encode('utf-16le') + b'\0\0'
        return {
            'Device Parameters': {
                '': [value('Bluetooth_UniqueID', unique_id, 1)],
            },
            'Properties': {
                '{995ef0b0-7eb3-4a8b-b9ce-068bb3f4af69}': {
                    '0004': {
                        '': [value('', bytes([address_type]), 0xFFFF0003)],
                    },
                },
            },
        }

    def bthle_device(adapter, mac, address_type):
        return {
            f'7&1a8a2b16&0&{mac}': pnp_instance(adapter, mac, address_type),
        }

    tree['ControlSet002']['Enum'] = {
        'BTHLE': {
            f'Dev_{W}': bthle_device(A, W, 1),
            # Conflicting BTHLE and BTHLEDevice address types are unusable.
            f'Dev_{V}': bthle_device(A, V, 1),
        },
        'BTHLEDevice': {
            f'{{00001812-0000-1000-8000-00805f9b34fb}}_Dev_VID&0000_PID&0000_REV&0000_{V}': {
                f'8&1&0&1': pnp_instance(A, V, 0),
            },
        },
    }

# Relative cell offsets start at the HBIN header. A negative size means allocated.
buf = bytearray(32)


def cell(payload):
    offset = len(buf)
    size = (len(payload) + 11) & ~7
    buf.extend(pack('<i', -size) + payload + bytes(size - 4 - len(payload)))
    return offset


def vk(item):
    name, data, kind = item
    raw, ptr = len(data), 0
    if raw <= 4:
        ptr = int.from_bytes(data, 'little')
        raw |= 0x80000000
    else:
        ptr = cell(data)
    return cell(pack('<2sHIIIHH', b'vk', len(name), raw, ptr, kind, 1, 0) + name.encode())


# A self-relative descriptor with a null DACL and no real owner or domain data.
descriptor = pack('<BBHIIII', 1, 0, 0x8004, 0, 0, 0, 0)
count = 0


def nk(name, children, parent=0xffffffff):
    global count
    count += 1
    if isinstance(children, list):
        children = {'': children}
    values = children.get('', [])
    keys = sorted((k for k in children if k), key=str.upper)
    pos = cell(bytes(76) + name.encode())
    subkeys = [nk(k, children[k], pos) for k in keys]
    index = cell(pack('<2sH', b'li', len(keys)) + b''.join(pack('<I', i) for i in subkeys)) if keys else 0xffffffff
    items = cell(b''.join(pack('<I', vk(v)) for v in values)) if values else 0xffffffff
    pack_into('<2sHQ15I2H', buf, pos + 4, b'nk', 0x2c if pos == 32 else 0x20,
              133000000000000000, 0, parent, len(keys), 0, index, 0xffffffff,
              len(values), items, sk, 0xffffffff, max(map(len, keys), default=0) * 2,
              0, max((len(v[0]) for v in values), default=0) * 2,
              max((len(v[1]) for v in values), default=0), 0, len(name), 0)
    return pos


# Reserve the security offset after the root NK. Build normally and fix up SK
# references by traversing allocated cells, never by scanning arbitrary bytes.
sk = 0xffffffff
root = nk('SYSTEM', tree)
sk = cell(pack('<2sHIIII', b'sk', 0, len(buf), len(buf), count, len(descriptor)) + descriptor)
pos = 32
while pos < sk:
    if buf[pos + 4:pos + 6] == b'nk':
        pack_into('<I', buf, pos + 48, sk)
    pos -= unpack_from('<i', buf, pos)[0]
free = 4096 - len(buf) % 4096
buf.extend(pack('<I', free) + bytes(free - 4))
pack_into('<4sII', buf, 0, b'hbin', 0, len(buf))
base = bytearray(4096)
pack_into('<4sIIQ7I', base, 0, b'regf', 7, 7, 133000000000000000, 1, 5, 0, 1, root, len(buf), 1)
base[48:60] = 'SYSTEM'.encode('utf-16le')
checksum = 0
for pos in range(0, 508, 4):
    checksum ^= unpack_from('<I', base, pos)[0]
pack_into('<I', base, 508, {0: 1, 0xffffffff: 0xfffffffe}.get(checksum, checksum))
(output or Path(__file__).with_name('SYSTEM')).write_bytes(base + buf)
