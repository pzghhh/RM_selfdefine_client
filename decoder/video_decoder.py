import serial
import threading
import time
import os
import queue
import numpy as np

# GStreamer 路径配置（保持不变）
gst_bin_path = r'C:\Users\I\AppData\Local\Programs\gstreamer\1.0\msvc_x86_64\bin'
if os.path.exists(gst_bin_path):
    os.add_dll_directory(gst_bin_path)
    os.environ['PATH'] = gst_bin_path + os.pathsep + os.environ['PATH']
import gi

gi.require_version('Gst', '1.0')
gi.require_version('GstApp', '1.0')
from gi.repository import Gst, GstApp, GLib

# ================= 配置区 =================
RECV_PORT = 'COM2'
BAUD_RATE = 921600
PKT_SIZE = 300
HDR = b'WHU'

# 新增：画质增强配置
DISPLAY_SCALE = 1        # 放大倍数
ENABLE_SHARPEN = True    # 是否开启锐化增强
# ==========================================

class VideoReceiver:
    def __init__(self):
        Gst.init(None)
        
        # 1. 初始化串口
        try:
            self.ser = serial.Serial(RECV_PORT, BAUD_RATE, timeout=0.1)
            print(f"成功打开接收串口: {RECV_PORT}")
        except Exception as e:
            print(f"无法打开串口: {e}")
            exit()

        # 2. 初始化 GStreamer 解码管道
        # 修改点：最后使用 appsink 替代 autovideosink，以便取回图像进行 OpenCV 处理
        pipeline_str = (
            "appsrc name=decoder_src format=time is-live=true ! "
            "h264parse ! "
            "avdec_h264 ! "
            "videoconvert ! "
            "video/x-raw,format=BGR ! "
            "appsink name=decoder_sink emit-signals=true sync=false"
        )
        self.pipeline = Gst.parse_launch(pipeline_str)
        self.appsrc = self.pipeline.get_by_name("decoder_src")
        self.appsink = self.pipeline.get_by_name("decoder_sink")
        
        # 3. 仿照 Node 架构，添加显示队列和线程
        self.frame_queue = queue.Queue(maxsize=3)
        self.is_running = True
        
        # 锐化算子
        self.sharpen_kernel = np.array([[0, -1, 0], [-1, 5, -1], [0, -1, 0]])

    def _on_new_sample(self, sink):
        """当 GStreamer 完成一帧解码后的回调"""
        sample = sink.emit("pull-sample")
        buf = sample.get_buffer()
        caps = sample.get_caps()
        
        # 获取画面尺寸
        height = caps.get_structure(0).get_value("height")
        width = caps.get_structure(0).get_value("width")
        
        # 转换为 numpy 数组
        success, map_info = buf.map(Gst.MapFlags.READ)
        if success:
            img = np.frombuffer(map_info.data, dtype=np.uint8).reshape((height, width, 3))
            try:
                # 放入队列供显示线程使用
                self.frame_queue.put_nowait(img.copy())
            except queue.Full:
                pass
            buf.unmap(map_info)
        return Gst.FlowReturn.OK

    def _display_loop(self):
        """仿照 video_decoder_node 的显示循环"""
        cv2.namedWindow('Enhanced Decoder', cv2.WINDOW_NORMAL)
        print("显示线程已启动")
        
        while self.is_running:
            try:
                img = self.frame_queue.get(timeout=0.05)
                
                # --- 画质增强处理 ---
                h, w = img.shape[:2]
                # 使用 INTER_CUBIC (三次插值) 获得比原代码更平滑的边缘
                img_disp = cv2.resize(
                    img, 
                    (w * DISPLAY_SCALE, h * DISPLAY_SCALE), 
                    interpolation=cv2.INTER_CUBIC
                )
                
                if ENABLE_SHARPEN:
                    # 锐化处理：增强低码率下丢失的边缘细节
                    img_disp = cv2.filter2D(img_disp, -1, self.sharpen_kernel)

                # 显示画面
                cv2.imshow('Enhanced Decoder', img_disp)
                
                if cv2.waitKey(1) & 0xFF == ord('q'):
                    self.is_running = False
                    break
            except queue.Empty:
                continue

        cv2.destroyAllWindows()

    def run(self):
        # 注册回调并启动管道
        self.appsink.connect("new-sample", self._on_new_sample)
        self.pipeline.set_state(Gst.State.PLAYING)
        
        # 启动显示线程
        display_thread = threading.Thread(target=self._display_loop)
        display_thread.start()
        
        print("解码管道已启动，等待数据...")
        buffer = bytearray()
        hdr_len = len(HDR) 
        
        try:
            while self.is_running:
                if self.ser.in_waiting > 0:
                    data = self.ser.read(self.ser.in_waiting)
                    buffer.extend(data)
                    
                    while len(buffer) >= PKT_SIZE:
                        if buffer[:hdr_len] == HDR:
                            payload = bytes(buffer[hdr_len:PKT_SIZE])
                            gst_buf = Gst.Buffer.new_wrapped(payload)
                            self.appsrc.emit("push-buffer", gst_buf)
                            del buffer[:PKT_SIZE]
                        else:
                            del buffer[0]
                else:
                    time.sleep(0.001)
                    
        except KeyboardInterrupt:
            print("用户终止程序")
        finally:
            self.is_running = False
            display_thread.join()
            self.cleanup()

    def cleanup(self):
        self.pipeline.set_state(Gst.State.NULL)
        if self.ser.is_open:
            self.ser.close()
        print("资源已释放")

if __name__ == "__main__":
    import cv2 # 确保导入
    receiver = VideoReceiver()
    receiver.run()