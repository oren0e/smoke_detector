#include "bsec_shim.h"

/* Bosch ships each config as a .txt file holding a comma-separated list of
 * bytes, meant to be #included inside an array initializer. setup_bsec.sh
 * copies the config you chose to config/bsec_config.txt. */
static const uint8_t k_bsec_config[] = {
#include "config/bsec_config.txt"
};

const uint8_t *bsec_shim_config(void) { return k_bsec_config; }
size_t bsec_shim_config_len(void) { return sizeof(k_bsec_config); }
