#pragma once
#include <stddef.h>
#include <stdint.h>

/* Serialized BSEC configuration blob (sensor model, supply voltage,
 * sample rate, calibration history length). */
const uint8_t *bsec_shim_config(void);
size_t bsec_shim_config_len(void);
