#!/bin/bash
# fetch the ADI linux (6.12, main) files relevant to IIO DMA streaming, for reading
mkdir -p ~/piiod/kern && cd ~/piiod/kern
for f in drivers/iio/buffer/industrialio-buffer-dma.c drivers/iio/buffer/industrialio-buffer-dmaengine.c \
         drivers/dma/dma-axi-dmac.c drivers/iio/industrialio-buffer.c drivers/net/ethernet/cadence/macb_main.c \
         drivers/net/ethernet/cadence/macb.h include/linux/iio/buffer-dma.h include/uapi/linux/iio/buffer.h; do
  curl -sfL -o "$(basename "$f")" "https://raw.githubusercontent.com/analogdevicesinc/linux/main/$f" || echo "FAIL $f"
done
ls -la
